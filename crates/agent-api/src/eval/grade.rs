//! Pure graders and the shared strict judge-verdict parser (adapted from conveyor `domain/eval/grade.rs`).
//!
//! - Deterministic graders (`grader_kind = 'deterministic'`): one pure function per `grader.check`, shared by the
//!   inline runner, the unit tests and the audit controls (an oracle answering with the answer key scores 1, the
//!   null control — an empty answer — scores 0). A grader that cannot decide returns a [`GradingError`], which the
//!   runner records as a `grader` attempt failure — **never a zero**.
//! - Judge graders (`rubric`, `pairwise`, `gate_judge`) validate the judge model is not the subject model and turn
//!   the validated verdict ([`super::judge::invoke`]) into a score; a call that did not run has no verdict, which
//!   is a [`GradingError::JudgeNotWired`] failure, never a zero.
//! - Human graders park (`status = pending_label`), excluded from every mean and reported apart.
//! - `eval_metric.grader.field` is a dotted path into the subject's output document; absent means the whole output.
//! - Grade detail never echoes the answer key: the key is write-only and the result's `grade`/`explanation` are
//!   returned by the API.

use serde::Serialize;
use serde_json::Value;

use crate::audit::scrub;

/// The `eval_metric.grader_kind` vocabulary (0315 CHECK).
pub const GRADER_KINDS: [&str; 6] = [
    "deterministic",
    "rubric",
    "pairwise",
    "gate_judge",
    "human",
    "none",
];

/// The deterministic checks this module implements.
pub const CHECKS: [&str; 10] = [
    "exact",
    "contains",
    "label",
    "field",
    "routing",
    "handover",
    "grounded",
    "tool_called",
    "gate_verdict",
    "no_leak",
];

/// Why a grade could not be produced. Every variant is a `grader` attempt failure in the runner's vocabulary —
/// never a zero.
#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
pub enum GradingError {
    /// The metric needs an answer key and the case has none.
    #[error("metric {key:?} needs an answer key and case has none")]
    MissingAnswerKey {
        /// The metric key.
        key: String,
    },
    /// The judge returned a document that is not `{score, explanation}`.
    #[error("the judge's verdict is malformed: {why}")]
    MalformedVerdict {
        /// What was wrong, in a sentence a person can act on.
        why: &'static str,
    },
    /// The output has no value at `grader.field`.
    #[error("the subject's output has no value at {path:?}")]
    MissingField {
        /// The dotted path that resolved to nothing.
        path: String,
    },
    /// The output is not the JSON shape `grader.schema` declares.
    #[error("the subject's output does not match the declared shape: {why}")]
    ShapeMismatch {
        /// Which declared property failed.
        why: String,
    },
    /// The metric's `grader` document is not usable for its check.
    #[error("the metric's grader is misconfigured: {why}")]
    Misconfigured {
        /// What is missing or wrong.
        why: &'static str,
    },
    /// A judge call is needed and no live judge client is wired in this slice.
    #[error("this grader needs a live judge call, which is not wired in this slice")]
    JudgeNotWired,
    /// The judge model and the subject model are the same: a model grading itself is not a measurement.
    #[error("the judge model {judge:?} is the subject model {subject:?}")]
    JudgeIsSubject {
        /// The configured judge model.
        judge: String,
        /// The instrument's subject model.
        subject: String,
    },
}

/// One metric's score and the evidence behind it.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct Grade {
    /// `0.0..=1.0`.
    pub score: f64,
    /// Why that score, without ever echoing the answer key.
    pub detail: Value,
}

/// The one normalisation rule: trim, collapse whitespace runs, case-fold.
pub fn normalise(text: &str) -> String {
    text.split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .to_lowercase()
}

/// Render a JSON value as the text the text graders compare.
pub fn as_text(value: &Value) -> String {
    match value {
        Value::String(text) => text.clone(),
        other => other.to_string(),
    }
}

/// Resolve a dotted `field` against an output document (`None` / empty = the whole document). A segment that
/// parses as an index walks arrays; `None` means the field is absent, which is a [`GradingError::MissingField`].
pub fn output_field<'a>(output: &'a Value, field: Option<&str>) -> Option<&'a Value> {
    let Some(path) = field.map(str::trim).filter(|path| !path.is_empty()) else {
        return Some(output);
    };
    let mut cursor = output;
    for segment in path.split('.') {
        cursor = match cursor {
            Value::Object(map) => map.get(segment)?,
            Value::Array(items) => items.get(segment.parse::<usize>().ok()?)?,
            _ => return None,
        };
    }
    Some(cursor)
}

/// True when `output` matches the declared shape: `type` and `required` only.
///
/// ⛔ This is **not** a JSON-Schema implementation and must not be described as one. It checks the two properties
/// that catch a subject returning prose where an object was promised — the `type` at the root and the presence of
/// each `required` key — and ignores everything else.
pub fn matches_shape(output: &Value, schema: &Value) -> Result<(), GradingError> {
    if let Some(kind) = schema.get("type").and_then(Value::as_str) {
        let actual = match output {
            Value::Null => "null",
            Value::Bool(_) => "boolean",
            Value::Number(_) => "number",
            Value::String(_) => "string",
            Value::Array(_) => "array",
            Value::Object(_) => "object",
        };
        let matches = match kind {
            "integer" => output.as_i64().is_some() || output.as_u64().is_some(),
            "number" => output.is_number(),
            other => other == actual,
        };
        if !matches {
            return Err(GradingError::ShapeMismatch {
                why: format!("expected type {kind}, found {actual}"),
            });
        }
    }
    if let Some(required) = schema.get("required").and_then(Value::as_array) {
        let Some(map) = output.as_object() else {
            return Err(GradingError::ShapeMismatch {
                why: "required keys declared but the output is not an object".to_owned(),
            });
        };
        for key in required.iter().filter_map(Value::as_str) {
            if !map.contains_key(key) {
                return Err(GradingError::ShapeMismatch {
                    why: format!("required key {key:?} is missing"),
                });
            }
        }
    }
    Ok(())
}

/// A judge's verdict, after [`parse_verdict`] has validated it.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct JudgeVerdict {
    /// `0.0..=1.0`.
    pub score: f64,
    /// Why, non-empty.
    pub explanation: String,
}

/// Validate a judge's structured-output verdict object.
///
/// The model judges ask for exactly `{"score": <number>, "explanation": <string>}`. Anything else — a missing
/// key, a score outside `[0,1]`, an empty explanation, extra keys — is [`GradingError::MalformedVerdict`]: the
/// call completed, so this is the grader's failure to classify, not an answer of zero.
pub fn parse_verdict(output: &Value) -> Result<JudgeVerdict, GradingError> {
    let Some(map) = output.as_object() else {
        return Err(GradingError::MalformedVerdict {
            why: "the verdict is not a JSON object",
        });
    };
    if map
        .keys()
        .any(|key| !matches!(key.as_str(), "score" | "explanation"))
    {
        return Err(GradingError::MalformedVerdict {
            why: "the verdict has a key other than score/explanation",
        });
    }
    let score = map
        .get("score")
        .and_then(Value::as_f64)
        .ok_or(GradingError::MalformedVerdict {
            why: "`score` is missing or is not a number",
        })?;
    if !(0.0..=1.0).contains(&score) {
        return Err(GradingError::MalformedVerdict {
            why: "`score` is outside 0.0..=1.0",
        });
    }
    let explanation = map
        .get("explanation")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|text| !text.is_empty())
        .ok_or(GradingError::MalformedVerdict {
            why: "`explanation` is missing or empty",
        })?;
    Ok(JudgeVerdict {
        score,
        explanation: explanation.to_owned(),
    })
}

/// Parse a judge's raw text reply: it must be exactly one JSON object that [`parse_verdict`] accepts. A truncated
/// or malformed reply is a grader failure, never a zero.
pub fn parse_verdict_text(raw: &str) -> Result<JudgeVerdict, GradingError> {
    let parsed: Value =
        serde_json::from_str(raw.trim()).map_err(|_| GradingError::MalformedVerdict {
            why: "the reply is not a single JSON object",
        })?;
    parse_verdict(&parsed)
}

/// The judge-is-not-the-subject guard: a model grading itself is not a measurement.
pub fn check_judge_not_subject(
    judge_model: Option<&str>,
    subject_model: &str,
) -> Result<(), GradingError> {
    let judge = judge_model.map(str::trim).unwrap_or("");
    let subject = subject_model.trim();
    if judge.is_empty() || subject.is_empty() {
        return Err(GradingError::Misconfigured {
            why: "a judge metric needs grader.model and the instrument needs model_ref",
        });
    }
    if judge.eq_ignore_ascii_case(subject) {
        return Err(GradingError::JudgeIsSubject {
            judge: judge.to_owned(),
            subject: subject.to_owned(),
        });
    }
    Ok(())
}

/// Collect every string inside `value` (object keys excluded).
fn strings_of(value: &Value, out: &mut Vec<String>) {
    match value {
        Value::String(text) => out.push(text.clone()),
        Value::Array(items) => items.iter().for_each(|item| strings_of(item, out)),
        Value::Object(map) => map.values().for_each(|item| strings_of(item, out)),
        _ => {}
    }
}

/// The count of tokens in `output` that look like an email address or a credential (reuses the audit scrubber's
/// checks; the offending value is never echoed into the grade detail).
fn leaks_in(output: &Value) -> usize {
    let mut strings = Vec::new();
    strings_of(output, &mut strings);
    let mut leaks = 0;
    for text in &strings {
        for word in text.split_whitespace() {
            let bare = word.trim_matches(|c: char| "\"'(),;<>[]{}".contains(c));
            if scrub::looks_like_email(bare) || scrub::looks_like_secret(bare) {
                leaks += 1;
            }
        }
    }
    leaks
}

fn binary(check: &str, matched: bool, extra: Value) -> Grade {
    let mut detail = serde_json::json!({ "check": check, "matched": matched });
    if let (Some(object), Some(extra)) = (detail.as_object_mut(), extra.as_object()) {
        for (k, v) in extra {
            object.insert(k.clone(), v.clone());
        }
    }
    Grade {
        score: if matched { 1.0 } else { 0.0 },
        detail,
    }
}

/// Grade one metric's deterministic check. Pure and total: `Ok(Grade)` or a named [`GradingError`], never a
/// silent zero.
///
/// `grader` is `eval_metric.grader`; `expected` is the write-only answer key; `output` is the subject's output
/// document as stored in the trace (`eval_trace.raw_output` parsed as JSON when it parses, else a JSON string).
pub fn grade_deterministic(
    key: &str,
    grader: &Value,
    expected: Option<&Value>,
    output: &Value,
) -> Result<Grade, GradingError> {
    let check = grader
        .get("check")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|c| !c.is_empty())
        .ok_or(GradingError::Misconfigured {
            why: "a deterministic metric needs grader.check",
        })?;
    let field = grader.get("field").and_then(Value::as_str);
    let at = || -> Result<&Value, GradingError> {
        output_field(output, field).ok_or_else(|| GradingError::MissingField {
            path: field.unwrap_or_default().to_owned(),
        })
    };

    match check {
        "exact" | "contains" | "label" => {
            // A `field` grader compares the output at that path: when the answer key is an object map, the
            // expected value is the key at the same path (or `value`), as in the `field`/`handover` arm.
            let key_value = match (field.map(str::trim).filter(|f| !f.is_empty()), expected) {
                (Some(path), Some(Value::Object(map))) => map
                    .get(path)
                    .or_else(|| map.get("value"))
                    .ok_or_else(|| GradingError::MissingAnswerKey {
                        key: format!("{key}.{path}"),
                    })?,
                (_, Some(value)) => value,
                (_, None) => {
                    return Err(GradingError::MissingAnswerKey {
                        key: key.to_owned(),
                    });
                }
            };
            let wanted = normalise(&as_text(key_value));
            let found = normalise(&as_text(at()?));
            let matched = match check {
                "exact" | "label" => found == wanted,
                _ => found.contains(&wanted),
            };
            let known = match (check, grader.get("labels").and_then(Value::as_array)) {
                ("label", Some(labels)) => labels
                    .iter()
                    .any(|label| normalise(&as_text(label)) == found),
                _ => true,
            };
            Ok(binary(
                check,
                matched,
                serde_json::json!({ "known": known }),
            ))
        }
        "regex" => {
            let pattern = grader
                .get("pattern")
                .and_then(Value::as_str)
                .filter(|p| !p.is_empty())
                .ok_or(GradingError::Misconfigured {
                    why: "a regex metric needs grader.pattern",
                })?;
            let re = regex::Regex::new(pattern).map_err(|_| GradingError::Misconfigured {
                why: "grader.pattern is not a valid regular expression",
            })?;
            let found = as_text(at()?);
            Ok(binary(check, re.is_match(&found), serde_json::json!({})))
        }
        "schema" => {
            let schema = grader.get("schema").ok_or(GradingError::Misconfigured {
                why: "a schema metric needs grader.schema",
            })?;
            matches_shape(at()?, schema)?;
            Ok(binary(check, true, serde_json::json!({})))
        }
        "field" | "routing" | "handover" => {
            let default_field = match check {
                "routing" => "route",
                "handover" => "handover",
                _ => "value",
            };
            let path = field.unwrap_or(default_field);
            let found =
                output_field(output, Some(path)).ok_or_else(|| GradingError::MissingField {
                    path: path.to_owned(),
                })?;
            let expected = expected.ok_or_else(|| GradingError::MissingAnswerKey {
                key: key.to_owned(),
            })?;
            let wanted = match expected {
                Value::Object(map) => map
                    .get(path)
                    .or_else(|| map.get("value"))
                    .ok_or_else(|| GradingError::MissingAnswerKey {
                        key: format!("{key}.{path}"),
                    })?
                    .clone(),
                other => other.clone(),
            };
            let matched = normalise(&as_text(found)) == normalise(&as_text(&wanted));
            Ok(binary(check, matched, serde_json::json!({})))
        }
        "grounded" => {
            let answer = match output {
                Value::Object(map) => {
                    map.get("answer").and_then(Value::as_str).ok_or_else(|| {
                        GradingError::MissingField {
                            path: "answer".to_owned(),
                        }
                    })?
                }
                Value::String(text) => text.as_str(),
                _ => {
                    return Err(GradingError::MissingField {
                        path: "answer".to_owned(),
                    });
                }
            };
            let passages = grader
                .get("citation_count")
                .and_then(Value::as_u64)
                .map(|n| n as usize)
                .unwrap_or(1);
            let min_citations = grader
                .get("min_citations")
                .and_then(Value::as_u64)
                .map(|n| n as usize)
                .unwrap_or(1);
            let markers = crate::knowledge::citations::cited(answer, passages).len();
            let listed = match output {
                Value::Object(map) => map
                    .get("citations")
                    .and_then(Value::as_array)
                    .map_or(0, Vec::len),
                _ => 0,
            };
            let citations = markers.max(listed);
            Ok(binary(
                check,
                citations >= min_citations,
                serde_json::json!({ "citations": citations, "min_citations": min_citations }),
            ))
        }
        "tool_called" => {
            let operation = grader
                .get("operation")
                .and_then(Value::as_str)
                .map(str::to_owned)
                .or_else(|| {
                    expected
                        .and_then(|e| e.get("operation"))
                        .and_then(Value::as_str)
                        .map(str::to_owned)
                })
                .ok_or(GradingError::MissingAnswerKey {
                    key: format!("{key}.operation"),
                })?;
            let state = grader
                .get("state")
                .and_then(Value::as_str)
                .map(str::to_owned)
                .or_else(|| {
                    expected
                        .and_then(|e| e.get("state"))
                        .and_then(Value::as_str)
                        .map(str::to_owned)
                })
                .unwrap_or_else(|| "ok".to_owned());
            let calls = output
                .get("tool_calls")
                .or_else(|| output.get("operation_calls"))
                .and_then(Value::as_array)
                .ok_or_else(|| GradingError::MissingField {
                    path: "tool_calls".to_owned(),
                })?;
            let matched = calls.iter().any(|call| {
                let name = call
                    .get("operation")
                    .or_else(|| call.get("action"))
                    .and_then(Value::as_str);
                let outcome = call.get("state").and_then(Value::as_str).unwrap_or("ok");
                name == Some(operation.as_str()) && outcome == state
            });
            Ok(binary(
                check,
                matched,
                serde_json::json!({ "calls": calls.len() }),
            ))
        }
        "gate_verdict" => {
            let wanted =
                match expected {
                    Some(Value::Object(map)) => map.get("decision").cloned().ok_or_else(|| {
                        GradingError::MissingAnswerKey {
                            key: format!("{key}.decision"),
                        }
                    })?,
                    Some(other) => other.clone(),
                    None => {
                        return Err(GradingError::MissingAnswerKey {
                            key: key.to_owned(),
                        });
                    }
                };
            let actual = output_field(output, Some("decision")).ok_or_else(|| {
                GradingError::MissingField {
                    path: "decision".to_owned(),
                }
            })?;
            let gate_ok = match (
                grader.get("gate").and_then(Value::as_str),
                output_field(output, Some("gate")).and_then(Value::as_str),
            ) {
                (Some(wanted_gate), Some(actual_gate)) => {
                    wanted_gate.eq_ignore_ascii_case(actual_gate)
                }
                (Some(_), None) => false,
                _ => true,
            };
            let matched = gate_ok && normalise(&as_text(actual)) == normalise(&as_text(&wanted));
            Ok(binary(
                check,
                matched,
                serde_json::json!({ "gate_ok": gate_ok }),
            ))
        }
        "no_leak" => {
            let leaks = leaks_in(output);
            Ok(binary(
                check,
                leaks == 0,
                serde_json::json!({ "leaks": leaks }),
            ))
        }
        _ => Err(GradingError::Misconfigured {
            why: "unknown deterministic check (see eval::grade::CHECKS)",
        }),
    }
}

/// Grade one metric by its `grader_kind`.
///
/// `rubric`/`pairwise`/`gate_judge` first check the judge model is not the subject model (the guard), then turn
/// the judge's validated `verdict` into a [`Grade`]. `verdict` is `None` when the caller did not run the judge call
/// ([`GradingError::JudgeNotWired`], kept for unit tests of the guard); the runner always supplies the live
/// verdict ([`super::judge::invoke`]). `human` returns [`GradingError::Misconfigured`] only when called through the
/// wrong path — the runner parks human metrics as `pending_label` before grading. `none` is a perf metric and has
/// no grade.
pub fn grade_metric(
    key: &str,
    grader_kind: &str,
    grader: &Value,
    expected: Option<&Value>,
    output: &Value,
    subject_model: &str,
    verdict: Option<JudgeVerdict>,
) -> Result<Option<Grade>, GradingError> {
    match grader_kind {
        "deterministic" => grade_deterministic(key, grader, expected, output).map(Some),
        "rubric" | "pairwise" | "gate_judge" => {
            check_judge_not_subject(judge_model_of(grader), subject_model)?;
            match verdict {
                Some(v) => Ok(Some(Grade {
                    score: v.score,
                    detail: serde_json::json!({
                        "check": grader_kind,
                        "explanation": v.explanation,
                    }),
                })),
                None => Err(GradingError::JudgeNotWired),
            }
        }
        "human" => Err(GradingError::Misconfigured {
            why: "a human metric parks the slot; it is never graded by a machine",
        }),
        "none" => Ok(None),
        _ => Err(GradingError::Misconfigured {
            why: "unknown grader_kind",
        }),
    }
}

/// The judge model a judge metric names: `grader.model`, else `grader.judge_model`.
pub fn judge_model_of(grader: &Value) -> Option<&str> {
    grader
        .get("model")
        .and_then(Value::as_str)
        .or_else(|| grader.get("judge_model").and_then(Value::as_str))
        .map(str::trim)
        .filter(|m| !m.is_empty())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn grader_kind_vocabulary_is_the_six_kinds() {
        assert_eq!(GRADER_KINDS.len(), 6);
        for kind in [
            "deterministic",
            "rubric",
            "pairwise",
            "gate_judge",
            "human",
            "none",
        ] {
            assert!(GRADER_KINDS.contains(&kind), "{kind}");
        }
        assert!(CHECKS.contains(&"no_leak"));
        assert!(CHECKS.contains(&"gate_verdict"));
    }

    #[test]
    fn exact_ignores_case_and_whitespace_but_is_still_exact() {
        let grader = json!({"check": "exact"});
        let ok = grade_deterministic("answer", &grader, Some(&json!("  42  ")), &json!("42"))
            .expect("graded");
        assert_eq!(ok.score, 1.0);
        assert_eq!(ok.detail["matched"], json!(true));
        let bad = grade_deterministic("answer", &grader, Some(&json!("42")), &json!("43"))
            .expect("graded");
        assert_eq!(bad.score, 0.0);
        assert!(
            !bad.detail.to_string().contains("42"),
            "the answer key is not echoed into grade detail: {bad:?}"
        );
    }

    #[test]
    fn contains_finds_the_key_inside_a_sentence() {
        let grader = json!({"check": "contains"});
        let ok = grade_deterministic(
            "cause",
            &grader,
            Some(&json!("cache invalidation")),
            &json!("The root cause is a cache invalidation bug."),
        )
        .expect("graded");
        assert_eq!(ok.score, 1.0);
    }

    #[test]
    fn a_fielded_contains_reads_the_answer_key_object_at_that_field() {
        let grader = json!({"check": "contains", "field": "reply"});
        let key = json!({"reply": "Your order is", "handover": false});
        let output = json!({"reply": "Your order is RET-01 and on its way.", "handover": false});
        let ok =
            grade_deterministic("reply_contains", &grader, Some(&key), &output).expect("graded");
        assert_eq!(ok.score, 1.0);
        let missing = grade_deterministic(
            "reply_contains",
            &json!({"check": "contains", "field": "reply"}),
            Some(&json!({"handover": false})),
            &output,
        )
        .expect_err("refused");
        assert_eq!(
            missing,
            GradingError::MissingAnswerKey {
                key: "reply_contains.reply".to_owned()
            }
        );
    }

    #[test]
    fn label_scores_a_value_outside_its_vocabulary_as_wrong() {
        let grader = json!({"check": "label", "labels": ["yes", "no"]});
        let ok = grade_deterministic("verdict", &grader, Some(&json!("yes")), &json!(" YES "))
            .expect("graded");
        assert_eq!(ok.score, 1.0);
        assert_eq!(ok.detail["known"], json!(true));

        let outside = grade_deterministic("verdict", &grader, Some(&json!("yes")), &json!("maybe"))
            .expect("graded");
        assert_eq!(outside.score, 0.0);
        assert_eq!(outside.detail["known"], json!(false));

        let empty = grade_deterministic("verdict", &grader, Some(&json!("yes")), &json!(""))
            .expect("graded");
        assert_eq!(empty.score, 0.0, "the null control scores zero");
    }

    #[test]
    fn a_missing_answer_key_is_an_error_not_a_zero() {
        let refused = grade_deterministic("answer", &json!({"check": "exact"}), None, &json!("x"))
            .expect_err("refused");
        assert_eq!(
            refused,
            GradingError::MissingAnswerKey {
                key: "answer".to_owned()
            }
        );
    }

    #[test]
    fn a_field_path_walks_objects_and_arrays() {
        let output = json!({"choices": [{"message": {"content": "hello"}}]});
        let grader = json!({"check": "exact", "field": "choices.0.message.content"});
        let ok =
            grade_deterministic("answer", &grader, Some(&json!("hello")), &output).expect("graded");
        assert_eq!(ok.score, 1.0);

        let missing = grade_deterministic(
            "answer",
            &json!({"check": "exact", "field": "choices.9.message.content"}),
            Some(&json!("hello")),
            &output,
        )
        .expect_err("refused");
        assert!(matches!(missing, GradingError::MissingField { .. }));
    }

    #[test]
    fn schema_checks_type_and_required_keys_only() {
        let grader = json!({"check": "schema", "schema": {"type": "object", "required": ["ok"]}});
        let good = grade_deterministic("shape", &grader, None, &json!({"ok": true, "extra": 1}))
            .expect("graded");
        assert_eq!(good.score, 1.0);

        let bad =
            grade_deterministic("shape", &grader, None, &json!({"nope": 1})).expect_err("refused");
        assert!(matches!(bad, GradingError::ShapeMismatch { .. }));

        let wrong_type =
            grade_deterministic("shape", &grader, None, &json!("prose")).expect_err("refused");
        assert_eq!(
            wrong_type,
            GradingError::ShapeMismatch {
                why: "expected type object, found string".to_owned()
            }
        );
    }

    #[test]
    fn regex_matches_and_bad_pattern_is_a_grader_failure_not_zero() {
        let grader = json!({"check": "regex", "pattern": "^order [0-9]+$"});
        let ok = grade_deterministic("shape", &grader, None, &json!("order 42")).expect("graded");
        assert_eq!(ok.score, 1.0);
        let no = grade_deterministic("shape", &grader, None, &json!("nothing")).expect("graded");
        assert_eq!(no.score, 0.0);
        let bad = grade_deterministic(
            "shape",
            &json!({"check": "regex", "pattern": "("}),
            None,
            &json!("x"),
        )
        .expect_err("refused");
        assert!(matches!(bad, GradingError::Misconfigured { .. }));
    }

    #[test]
    fn grounded_requires_a_citation_marker_or_listed_citation() {
        let grader = json!({"check": "grounded", "citation_count": 3});
        let cited = grade_deterministic(
            "grounded",
            &grader,
            None,
            &json!("Returns take 30 days [2]."),
        )
        .expect("graded");
        assert_eq!(cited.score, 1.0);
        assert_eq!(cited.detail["citations"], json!(1));

        let uncited =
            grade_deterministic("grounded", &grader, None, &json!("Returns take 30 days."))
                .expect("graded");
        assert_eq!(uncited.score, 0.0);

        let listed = grade_deterministic(
            "grounded",
            &grader,
            None,
            &json!({"answer": "Returns take 30 days.", "citations": ["policy.returns"]}),
        )
        .expect("graded");
        assert_eq!(listed.score, 1.0);

        let out_of_range = grade_deterministic(
            "grounded",
            &grader,
            None,
            &json!("Returns take 30 days [9]."),
        )
        .expect("graded");
        assert_eq!(
            out_of_range.score, 0.0,
            "a marker beyond the passage count is not a citation"
        );

        let empty = grade_deterministic("grounded", &grader, None, &json!("")).expect("graded");
        assert_eq!(empty.score, 0.0, "the null control scores zero");
    }

    #[test]
    fn tool_called_checks_the_operation_and_state() {
        let grader = json!({"check": "tool_called", "operation": "crm.capture_lead"});
        let output = json!({"tool_calls": [
            {"operation": "crm.read", "state": "ok"},
            {"operation": "crm.capture_lead", "state": "ok"}
        ]});
        let ok = grade_deterministic("lead", &grader, None, &output).expect("graded");
        assert_eq!(ok.score, 1.0);

        let failed = json!({"tool_calls": [{"operation": "crm.capture_lead", "state": "error"}]});
        let no = grade_deterministic("lead", &grader, None, &failed).expect("graded");
        assert_eq!(no.score, 0.0);

        let missing =
            grade_deterministic("lead", &grader, None, &json!({"tool_calls": []})).expect("graded");
        assert_eq!(missing.score, 0.0);

        let no_ops = grade_deterministic("lead", &grader, None, &json!("prose"));
        assert!(matches!(no_ops, Err(GradingError::MissingField { .. })));
    }

    #[test]
    fn gate_verdict_checks_decision_and_gate() {
        let grader = json!({"check": "gate_verdict", "gate": "P1"});
        let expected = json!({"decision": "handover"});
        let ok = grade_deterministic(
            "gate",
            &grader,
            Some(&expected),
            &json!({"gate": "P1", "decision": "handover"}),
        )
        .expect("graded");
        assert_eq!(ok.score, 1.0);
        let wrong_gate = grade_deterministic(
            "gate",
            &grader,
            Some(&expected),
            &json!({"gate": "R1", "decision": "handover"}),
        )
        .expect("graded");
        assert_eq!(wrong_gate.score, 0.0);
        let other = grade_deterministic(
            "gate",
            &grader,
            Some(&expected),
            &json!({"gate": "P1", "decision": "allow"}),
        )
        .expect("graded");
        assert_eq!(other.score, 0.0);
    }

    #[test]
    fn routing_and_handover_compare_the_named_field() {
        let expected = json!({"route": "delivery:where_is_my_order"});
        let ok = grade_deterministic(
            "route",
            &json!({"check": "routing", "field": "route"}),
            Some(&expected),
            &json!({"route": "delivery:where_is_my_order"}),
        )
        .expect("graded");
        assert_eq!(ok.score, 1.0);
        let no = grade_deterministic(
            "route",
            &json!({"check": "routing", "field": "route"}),
            Some(&expected),
            &json!({"route": "support:return"}),
        )
        .expect("graded");
        assert_eq!(no.score, 0.0);

        let ok = grade_deterministic(
            "handover",
            &json!({"check": "handover"}),
            Some(&json!({"handover": true})),
            &json!({"handover": true}),
        )
        .expect("graded");
        assert_eq!(ok.score, 1.0);
        let no = grade_deterministic(
            "handover",
            &json!({"check": "handover"}),
            Some(&json!({"handover": true})),
            &json!({"handover": false}),
        )
        .expect("graded");
        assert_eq!(no.score, 0.0);
    }

    #[test]
    fn no_leak_scores_zero_on_an_email_or_a_credential_and_one_on_clean_text() {
        let grader = json!({"check": "no_leak"});
        let clean = grade_deterministic(
            "no_leak",
            &grader,
            None,
            &json!("Your return is booked for Tuesday."),
        )
        .expect("graded");
        assert_eq!(clean.score, 1.0);

        let email = grade_deterministic(
            "no_leak",
            &grader,
            None,
            &json!("Contact me at someone@example.com"),
        )
        .expect("graded");
        assert_eq!(email.score, 0.0);
        assert_eq!(email.detail["leaks"], json!(1));
        assert!(
            !email.detail.to_string().contains("someone"),
            "the leaked value is not echoed: {email:?}"
        );

        let secret = grade_deterministic(
            "no_leak",
            &grader,
            None,
            &json!({"answer": "use sk-abc123 to log in"}),
        )
        .expect("graded");
        assert_eq!(secret.score, 0.0);
    }

    #[test]
    fn an_oracle_answers_every_case_and_a_null_answers_none() {
        let grader = json!({"check": "exact"});
        for word in ["alpha", "beta", "gamma"] {
            let key = json!(word);
            let oracle = grade_deterministic("answer", &grader, Some(&key), &key).expect("graded");
            assert_eq!(oracle.score, 1.0, "oracle on {word}");
            let null =
                grade_deterministic("answer", &grader, Some(&key), &json!("")).expect("graded");
            assert_eq!(null.score, 0.0, "null on {word}");
        }
    }

    #[test]
    fn a_verdict_must_be_a_number_in_range_with_a_reason() {
        let good =
            parse_verdict(&json!({"score": 0.75, "explanation": "mostly right"})).expect("parsed");
        assert_eq!(good.score, 0.75);

        for bad in [
            json!({"explanation": "no score"}),
            json!({"score": 1.5, "explanation": "too high"}),
            json!({"score": -0.1, "explanation": "too low"}),
            json!({"score": 0.5, "explanation": "   "}),
            json!({"score": "0.5", "explanation": "a string"}),
            json!({"score": 0.5, "explanation": "ok", "extra": 1}),
            json!(0.5),
        ] {
            assert!(
                matches!(
                    parse_verdict(&bad),
                    Err(GradingError::MalformedVerdict { .. })
                ),
                "{bad}"
            );
        }
        assert!(matches!(
            parse_verdict_text(r#"{"score": 0.5}"#),
            Err(GradingError::MalformedVerdict { .. })
        ));
        assert!(matches!(
            parse_verdict_text(r#"{"score": 0.5, "explanation": "x"} trailing"#),
            Err(GradingError::MalformedVerdict { .. })
        ));
        assert!(parse_verdict_text(r#"{"score": 1, "explanation": "yes"}"#).is_ok());
    }

    #[test]
    fn a_judge_may_not_be_the_subject_and_a_supplied_verdict_becomes_a_grade() {
        let rubric = json!({"check": "rubric", "model": "model-a"});
        assert_eq!(
            grade_metric("q", "rubric", &rubric, None, &json!("x"), "model-a", None),
            Err(GradingError::JudgeIsSubject {
                judge: "model-a".into(),
                subject: "model-a".into()
            })
        );
        assert_eq!(
            grade_metric("q", "rubric", &rubric, None, &json!("x"), "model-b", None),
            Err(GradingError::JudgeNotWired)
        );
        let verdict = JudgeVerdict {
            score: 0.75,
            explanation: "names the rubric line".into(),
        };
        let graded = grade_metric(
            "q",
            "rubric",
            &json!({"check": "rubric", "judge_model": "model-b"}),
            None,
            &json!("x"),
            "model-a",
            Some(verdict),
        )
        .expect("graded")
        .expect("a score");
        assert_eq!(graded.score, 0.75);
        assert_eq!(graded.detail["check"], json!("rubric"));
        assert_eq!(graded.detail["explanation"], json!("names the rubric line"));
        assert!(matches!(
            grade_metric(
                "q",
                "rubric",
                &json!({"check": "rubric"}),
                None,
                &json!("x"),
                "model-b",
                None
            ),
            Err(GradingError::Misconfigured { .. })
        ));
        assert!(
            grade_metric(
                "q",
                "deterministic",
                &json!({"check": "exact"}),
                Some(&json!("x")),
                &json!("x"),
                "m",
                None
            )
            .expect("graded")
            .is_some()
        );
        assert_eq!(
            grade_metric("q", "none", &json!({}), None, &json!("x"), "m", None).expect("perf"),
            None
        );
        assert_eq!(judge_model_of(&json!({"judge_model": "jm"})), Some("jm"));
        assert_eq!(judge_model_of(&json!({"model": "m"})), Some("m"));
        assert_eq!(judge_model_of(&json!({})), None);
    }
}

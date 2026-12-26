//! Format adapters for tenant service endpoints (tenant-services v1 `format_definitions`).
//!
//! Request paths, probe paths and auth headers come from the contract catalogue. The runtime's chat
//! formats are OpenAI chat, the inference router, Anthropic Messages and Google generateContent;
//! `systemone_jev` is the decision-model Jev format (handled by the gates client). Speech and native
//! formats expose their path directly.
use serde_json::{Map, Value, json};

use super::format_def;

/// Whether `api_format` is a chat-completions-like LLM format (the four chat decision formats).
pub fn is_chat_format(api_format: &str) -> bool {
    matches!(
        api_format,
        "openai_chat" | "inference_router" | "anthropic_messages" | "google_generate_content"
    )
}

/// Append `path` to `base` after trimming a trailing `/` on the base (the contract base URL
/// rule), without repeating a version/API prefix the tenant already included. URL-aware: a query on
/// the base is preserved after the appended path (and a query on `path` is appended after it with
/// `&`), the same semantics as care-bus-agents `join_url`. A `#fragment` is never introduced; an
/// unparseable base or a fragment falls back to the textual join so the destination policy refuses
/// it instead of panicking.
pub fn join_url(base: &str, path_and_query: &str) -> String {
    join_url_checked(base, path_and_query).unwrap_or_else(|| legacy_join_url(base, path_and_query))
}

/// [`join_url`], `None` when `base` is not a URL or either side carries a fragment.
pub fn join_url_checked(base: &str, path_and_query: &str) -> Option<String> {
    let mut url = reqwest::Url::parse(base.trim()).ok()?;
    if url.fragment().is_some() || path_and_query.contains('#') {
        return None;
    }
    let (raw_path, incoming_query) = path_and_query
        .split_once('?')
        .map_or((path_and_query, None), |(p, q)| (p, Some(q)));
    let base_query = url.query().filter(|q| !q.is_empty()).map(str::to_owned);
    let base_path = url.path().trim_end_matches('/').to_owned();
    let normalized = if raw_path.starts_with('/') {
        raw_path.to_owned()
    } else {
        format!("/{raw_path}")
    };
    let first = normalized
        .trim_start_matches('/')
        .split('/')
        .next()
        .unwrap_or("");
    let path = if !first.is_empty() && base_path.ends_with(&format!("/{first}")) {
        let prefix = format!("/{first}");
        format!(
            "{base_path}{}",
            normalized.strip_prefix(&prefix).unwrap_or("")
        )
    } else {
        format!("{base_path}{normalized}")
    };
    let query = match (
        base_query,
        incoming_query.filter(|q| !q.is_empty()).map(str::to_owned),
    ) {
        (Some(base), Some(incoming)) => Some(format!("{base}&{incoming}")),
        (Some(base), None) => Some(base),
        (None, Some(incoming)) => Some(incoming),
        (None, None) => None,
    };
    url.set_path(&path);
    url.set_query(query.as_deref());
    url.set_fragment(None);
    Some(url.to_string())
}

/// The historical textual join, used only when [`join_url_checked`] cannot parse the base or a
/// fragment is present (the destination policy then refuses the URL).
fn legacy_join_url(base: &str, path: &str) -> String {
    let base = base.trim_end_matches('/');
    let normalized = if path.starts_with('/') {
        path.to_owned()
    } else {
        format!("/{path}")
    };
    let first = normalized
        .trim_start_matches('/')
        .split('/')
        .next()
        .unwrap_or("");
    if !first.is_empty() && base.ends_with(&format!("/{first}")) {
        let prefix = format!("/{first}");
        format!("{base}{}", normalized.strip_prefix(&prefix).unwrap_or(""))
    } else {
        format!("{base}{normalized}")
    }
}

/// The request path of `format` from `format_definitions` (substituting `{model}` when present).
pub fn request_path(format: &str, model: &str) -> Option<String> {
    let def = format_def(format)?;
    let path = def.path.as_deref()?;
    Some(path.replace("{model}", model))
}

/// The probe path of `format` from `format_definitions`.
pub fn probe_path(format: &str) -> Option<String> {
    format_def(format)?.probe_path.clone()
}

/// The full probe URL: base URL (trailing slash trimmed) + the format's probe path.
pub fn probe_url(base: &str, format: &str) -> Option<String> {
    Some(join_url(base, &probe_path(format)?))
}

/// The format's probe path at the ORIGIN of `base`: keep the scheme, host and port of `base`, set the
/// path to the format's probe path and clear any query or fragment. The estate inference-router serves
/// its health check at the ROOT `GET /health` while the configured internal base carries the `/api`
/// request prefix, so appending the probe path (`/api/health`) would 404. `None` when `base` is not a
/// URL or the format has no probe path.
pub fn origin_probe_url(base: &str, format: &str) -> Option<String> {
    let path = probe_path(format)?;
    let mut url = reqwest::Url::parse(base.trim()).ok()?;
    url.set_path(&path);
    url.set_query(None);
    url.set_fragment(None);
    Some(url.to_string())
}

/// The full chat request URL for `format`.
pub fn chat_url(base: &str, format: &str, model: &str) -> Option<String> {
    Some(join_url(base, &request_path(format, model)?))
}

/// Apply the format's token header to a request. `None`/empty token sends no auth header.
pub fn apply_auth(
    mut req: reqwest::RequestBuilder,
    format: &str,
    token: Option<&str>,
) -> reqwest::RequestBuilder {
    let Some(token) = token.filter(|t| !t.is_empty()) else {
        return req;
    };
    let def = format_def(format);
    let header = def
        .as_ref()
        .and_then(|d| d.auth_header.as_deref())
        .unwrap_or("Authorization: Bearer");
    match header {
        "x-api-key" => {
            req = req.header("x-api-key", token);
            if format == "anthropic_messages" {
                req = req.header("anthropic-version", "2023-06-01");
            }
            req
        }
        "x-goog-api-key" => req.header("x-goog-api-key", token),
        _ => req.bearer_auth(token),
    }
}

/// Encode an OpenAI-chat-style body into the wire body of `format`. OpenAI chat and the inference
/// router take the body unchanged.
pub fn encode_chat_body(format: &str, body: &Value) -> Value {
    match format {
        "anthropic_messages" => encode_anthropic(body),
        "google_generate_content" => encode_google(body),
        _ => body.clone(),
    }
}

fn message_text(content: &Value) -> String {
    match content {
        Value::String(s) => s.clone(),
        Value::Array(parts) => parts
            .iter()
            .filter_map(|p| {
                p.as_str()
                    .map(str::to_owned)
                    .or_else(|| p.get("text").and_then(Value::as_str).map(str::to_owned))
            })
            .collect::<Vec<_>>()
            .join("\n"),
        Value::Null => String::new(),
        other => other.to_string(),
    }
}

fn messages(body: &Value) -> Vec<(String, String)> {
    body.get("messages")
        .and_then(Value::as_array)
        .map(|a| {
            a.iter()
                .filter_map(|m| {
                    let role = m.get("role").and_then(Value::as_str)?;
                    let text = message_text(m.get("content").unwrap_or(&Value::Null));
                    Some((role.to_ascii_lowercase(), text))
                })
                .collect()
        })
        .unwrap_or_default()
}

fn encode_anthropic(body: &Value) -> Value {
    let all = messages(body);
    let system = all
        .iter()
        .filter(|(r, _)| r == "system")
        .map(|(_, t)| t.as_str())
        .collect::<Vec<_>>()
        .join("\n\n");
    let chat: Vec<Value> = all
        .iter()
        .filter(|(r, _)| r != "system")
        .map(|(r, t)| {
            let role = if r == "assistant" {
                "assistant"
            } else {
                "user"
            };
            json!({"role": role, "content": t})
        })
        .collect();
    let mut out = Map::new();
    if let Some(model) = body.get("model") {
        out.insert("model".into(), model.clone());
    }
    out.insert(
        "max_tokens".into(),
        body.get("max_tokens").cloned().unwrap_or(json!(1024)),
    );
    if !system.is_empty() {
        out.insert("system".into(), json!(system));
    }
    out.insert("messages".into(), Value::Array(chat));
    if let Some(t) = body.get("temperature") {
        out.insert("temperature".into(), t.clone());
    }
    if let Some(stream) = body.get("stream") {
        out.insert("stream".into(), stream.clone());
    }
    Value::Object(out)
}

fn encode_google(body: &Value) -> Value {
    let all = messages(body);
    let system = all
        .iter()
        .filter(|(r, _)| r == "system")
        .map(|(_, t)| t.as_str())
        .collect::<Vec<_>>()
        .join("\n\n");
    let contents: Vec<Value> = all
        .iter()
        .filter(|(r, _)| r != "system")
        .map(|(r, t)| {
            let role = if r == "assistant" { "model" } else { "user" };
            json!({"role": role, "parts": [{"text": t}]})
        })
        .collect();
    let mut out = Map::new();
    out.insert("contents".into(), Value::Array(contents));
    if !system.is_empty() {
        out.insert(
            "systemInstruction".into(),
            json!({"parts": [{"text": system}]}),
        );
    }
    let mut generation = Map::new();
    if let Some(t) = body.get("temperature") {
        generation.insert("temperature".into(), t.clone());
    }
    if let Some(m) = body.get("max_tokens") {
        generation.insert("maxOutputTokens".into(), m.clone());
    }
    if body.get("response_format").is_some() {
        generation.insert("responseMimeType".into(), json!("application/json"));
    }
    if !generation.is_empty() {
        out.insert("generationConfig".into(), Value::Object(generation));
    }
    Value::Object(out)
}

/// Decode a provider answer into the OpenAI chat-completions shape the runtime callers parse
/// (`choices[0].message.content`, `choices[0].finish_reason`, `usage.prompt_tokens/completion_tokens`).
pub fn decode_chat_response(format: &str, v: Value) -> Value {
    match format {
        "anthropic_messages" => decode_anthropic(&v),
        "google_generate_content" => decode_google(&v),
        _ => v,
    }
}

/// One parsed streaming chunk of a chat format (OpenAI `chat.completion.chunk`, an Anthropic SSE
/// event, or a Google `generateContent` chunk).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct StreamChunk {
    pub text: Option<String>,
    pub input_tokens: Option<u64>,
    pub output_tokens: Option<u64>,
    pub done: bool,
    pub error: bool,
}

/// Parse one SSE `data:` JSON payload for `format` into a format-neutral chunk. `error` is set
/// when the provider reported an error object; `done` when the stream signalled its own end
/// (Anthropic `message_stop`).
pub fn decode_stream_chunk(format: &str, v: &Value) -> StreamChunk {
    match format {
        "anthropic_messages" => match v["type"].as_str() {
            Some("message_start") => StreamChunk {
                input_tokens: v["message"]["usage"]["input_tokens"].as_u64(),
                ..StreamChunk::default()
            },
            Some("content_block_delta") => StreamChunk {
                text: v["delta"]["text"]
                    .as_str()
                    .filter(|t| !t.is_empty())
                    .map(str::to_owned),
                ..StreamChunk::default()
            },
            Some("message_delta") => StreamChunk {
                output_tokens: v["usage"]["output_tokens"].as_u64(),
                ..StreamChunk::default()
            },
            Some("message_stop") => StreamChunk {
                done: true,
                ..StreamChunk::default()
            },
            Some("error") => StreamChunk {
                error: true,
                ..StreamChunk::default()
            },
            _ => StreamChunk::default(),
        },
        "google_generate_content" => {
            let error = !v["error"].is_null();
            let decoded = decode_google(v);
            StreamChunk {
                text: decoded["choices"][0]["message"]["content"]
                    .as_str()
                    .filter(|t| !t.is_empty())
                    .map(str::to_owned),
                input_tokens: decoded["usage"]["prompt_tokens"].as_u64(),
                output_tokens: decoded["usage"]["completion_tokens"].as_u64(),
                done: false,
                error,
            }
        }
        _ => StreamChunk {
            text: v["choices"][0]["delta"]["content"]
                .as_str()
                .filter(|t| !t.is_empty())
                .map(str::to_owned),
            input_tokens: v["usage"]["prompt_tokens"].as_u64(),
            output_tokens: v["usage"]["completion_tokens"].as_u64(),
            done: false,
            error: !v["error"].is_null(),
        },
    }
}

fn decode_anthropic(v: &Value) -> Value {
    let content = v["content"]
        .as_array()
        .map(|a| {
            a.iter()
                .filter(|b| {
                    b.get("type")
                        .and_then(Value::as_str)
                        .is_none_or(|t| t == "text")
                })
                .filter_map(|b| b.get("text").and_then(Value::as_str))
                .collect::<Vec<_>>()
                .join("")
        })
        .unwrap_or_default();
    let finish = match v["stop_reason"].as_str() {
        Some("max_tokens") => "length",
        Some("tool_use") => "tool_calls",
        _ => "stop",
    };
    json!({
        "choices": [{"message": {"role": "assistant", "content": content}, "finish_reason": finish}],
        "usage": {
            "prompt_tokens": v["usage"]["input_tokens"].as_i64().unwrap_or(0),
            "completion_tokens": v["usage"]["output_tokens"].as_i64().unwrap_or(0),
        }
    })
}

fn decode_google(v: &Value) -> Value {
    let content = v["candidates"][0]["content"]["parts"]
        .as_array()
        .map(|a| {
            a.iter()
                // a thinking part (`"thought": true`) is the model's reasoning, never the answer
                .filter(|p| p.get("thought").and_then(Value::as_bool) != Some(true))
                .filter_map(|p| p.get("text").and_then(Value::as_str))
                .collect::<Vec<_>>()
                .join("")
        })
        .unwrap_or_default();
    let finish = match v["candidates"][0]["finishReason"].as_str() {
        Some("MAX_TOKENS") => "length",
        _ => "stop",
    };
    json!({
        "choices": [{"message": {"role": "assistant", "content": content}, "finish_reason": finish}],
        "usage": {
            "prompt_tokens": v["usageMetadata"]["promptTokenCount"].as_i64().unwrap_or(0),
            "completion_tokens": v["usageMetadata"]["candidatesTokenCount"].as_i64().unwrap_or(0),
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn join_url_does_not_repeat_a_version_prefix() {
        assert_eq!(
            join_url("https://provider.example/v1", "/v1/chat/completions"),
            "https://provider.example/v1/chat/completions"
        );
        assert_eq!(
            join_url("https://provider.example", "/v1/chat/completions"),
            "https://provider.example/v1/chat/completions"
        );
        assert_eq!(
            join_url("https://router.example/api", "/api/chat/completions"),
            "https://router.example/api/chat/completions"
        );
        assert_eq!(
            join_url(
                "https://generativelanguage.example/v1beta",
                "/v1beta/models"
            ),
            "https://generativelanguage.example/v1beta/models"
        );
        assert_eq!(
            join_url("https://laya.example/v1", "/v1/systemone"),
            "https://laya.example/v1/systemone"
        );
    }

    #[test]
    fn paths_follow_the_contract_format_definitions() {
        assert_eq!(
            chat_url("https://provider.example/v1/", "openai_chat", "m").as_deref(),
            Some("https://provider.example/v1/chat/completions")
        );
        assert_eq!(
            chat_url("https://router.example", "inference_router", "m").as_deref(),
            Some("https://router.example/api/chat/completions")
        );
        assert_eq!(
            chat_url("https://api.anthropic.com", "anthropic_messages", "claude").as_deref(),
            Some("https://api.anthropic.com/v1/messages")
        );
        assert_eq!(
            chat_url(
                "https://generativelanguage.example",
                "google_generate_content",
                "g-1"
            )
            .as_deref(),
            Some("https://generativelanguage.example/v1beta/models/g-1:generateContent")
        );
        assert_eq!(
            probe_url("https://provider.example", "openai_chat").as_deref(),
            Some("https://provider.example/v1/models")
        );
        assert_eq!(
            probe_url("https://api.anthropic.com", "anthropic_messages").as_deref(),
            Some("https://api.anthropic.com/v1/models")
        );
        assert_eq!(
            probe_url(
                "https://generativelanguage.example",
                "google_generate_content"
            )
            .as_deref(),
            Some("https://generativelanguage.example/v1beta/models")
        );
        assert_eq!(
            probe_url("https://svc.example", "/api/svg").as_deref(),
            Some("https://svc.example/health/ready")
        );
        assert_eq!(
            probe_url("https://laya.example", "systemone_jev").as_deref(),
            Some("https://laya.example/health")
        );
        assert_eq!(
            probe_url("https://strata.example", "native").as_deref(),
            Some("https://strata.example/health")
        );
    }

    #[test]
    fn origin_probe_url_keeps_the_origin_and_the_root_probe_path() {
        // The estate inference-router serves /health at the origin, not under the /api prefix of its
        // configured internal base.
        assert_eq!(
            origin_probe_url("http://router.router:8150/api", "inference_router").as_deref(),
            Some("http://router.router:8150/health")
        );
        assert_eq!(
            origin_probe_url("http://router.router:8150", "inference_router").as_deref(),
            Some("http://router.router:8150/health")
        );
        // Scheme, host and port are preserved; a query or fragment on the base is dropped.
        assert_eq!(
            origin_probe_url(
                "https://router.example:9443/api?x=1#frag",
                "inference_router"
            )
            .as_deref(),
            Some("https://router.example:9443/health")
        );
        assert_eq!(
            probe_url("http://router.router:8150/api", "inference_router").as_deref(),
            Some("http://router.router:8150/api/health")
        );
        assert_eq!(
            origin_probe_url("http://router.router:8150/api", "no_such_format"),
            None
        );
        assert_eq!(origin_probe_url("not a url", "inference_router"), None);
    }

    #[test]
    fn openai_body_is_unchanged_and_anthropic_is_adapted() {
        let body = json!({
            "model": "claude-test",
            "messages": [
                {"role": "system", "content": "be brief"},
                {"role": "user", "content": "hi"}
            ],
            "max_tokens": 64,
            "temperature": 0
        });
        assert_eq!(encode_chat_body("openai_chat", &body), body);
        let a = encode_chat_body("anthropic_messages", &body);
        assert_eq!(a["model"], "claude-test");
        assert_eq!(a["system"], "be brief");
        assert_eq!(a["max_tokens"], 64);
        assert_eq!(a["messages"], json!([{"role": "user", "content": "hi"}]));
        let stream = encode_chat_body(
            "anthropic_messages",
            &json!({
                "model": "claude-test",
                "messages": [{"role": "user", "content": "hi"}],
                "stream": true
            }),
        );
        assert_eq!(stream["stream"], true);
    }

    #[test]
    fn stream_chunks_decode_for_each_chat_format() {
        let o = decode_stream_chunk(
            "openai_chat",
            &json!({"choices": [{"delta": {"content": "hi"}}]}),
        );
        assert_eq!(o.text.as_deref(), Some("hi"));
        let a = decode_stream_chunk(
            "anthropic_messages",
            &json!({"type": "content_block_delta", "delta": {"type": "text_delta", "text": "hi"}}),
        );
        assert_eq!(a.text.as_deref(), Some("hi"));
        let g = decode_stream_chunk(
            "google_generate_content",
            &json!({"candidates": [{"content": {"parts": [{"text": "hi"}]}}],
                    "usageMetadata": {"promptTokenCount": 2, "candidatesTokenCount": 1}}),
        );
        assert_eq!(g.text.as_deref(), Some("hi"));
        assert_eq!((g.input_tokens, g.output_tokens), (Some(2), Some(1)));
    }

    #[test]
    fn google_body_and_answer_are_adapted() {
        let body = json!({
            "model": "gemini",
            "messages": [
                {"role": "system", "content": "be brief"},
                {"role": "user", "content": "hi"}
            ],
            "max_tokens": 64,
            "temperature": 0
        });
        let g = encode_chat_body("google_generate_content", &body);
        assert_eq!(
            g["contents"],
            json!([{"role": "user", "parts": [{"text": "hi"}]}])
        );
        assert_eq!(g["systemInstruction"]["parts"][0]["text"], "be brief");
        assert_eq!(g["generationConfig"]["maxOutputTokens"], 64);
        let decoded = decode_chat_response(
            "google_generate_content",
            json!({
                "candidates": [{"content": {"parts": [{"text": "{\"ok\":true}"}]}, "finishReason": "STOP"}],
                "usageMetadata": {"promptTokenCount": 7, "candidatesTokenCount": 3}
            }),
        );
        assert_eq!(decoded["choices"][0]["message"]["content"], "{\"ok\":true}");
        assert_eq!(decoded["usage"]["prompt_tokens"], 7);
        assert_eq!(decoded["usage"]["completion_tokens"], 3);
    }

    #[test]
    fn google_thinking_parts_are_not_the_answer() {
        let resp = json!({
            "candidates": [{"content": {"parts": [
                {"text": "plan the answer", "thought": true},
                {"text": "hello"}
            ]}, "finishReason": "STOP"}],
            "usageMetadata": {"promptTokenCount": 2, "candidatesTokenCount": 1}
        });
        let decoded = decode_chat_response("google_generate_content", resp.clone());
        assert_eq!(decoded["choices"][0]["message"]["content"], "hello");
        let chunk = decode_stream_chunk("google_generate_content", &resp);
        assert_eq!(chunk.text.as_deref(), Some("hello"));
        // a thought-only reply is empty, never the trace
        let only = decode_chat_response(
            "google_generate_content",
            json!({"candidates": [{"content": {"parts": [{"text": "plan", "thought": true}]}}]}),
        );
        assert_eq!(only["choices"][0]["message"]["content"], "");
    }

    #[test]
    fn anthropic_answer_is_decoded_to_openai_shape() {
        let d = decode_chat_response(
            "anthropic_messages",
            json!({
                "content": [{"type": "text", "text": "hello"}],
                "stop_reason": "end_turn",
                "usage": {"input_tokens": 11, "output_tokens": 4}
            }),
        );
        assert_eq!(d["choices"][0]["message"]["content"], "hello");
        assert_eq!(d["choices"][0]["finish_reason"], "stop");
        assert_eq!(d["usage"]["prompt_tokens"], 11);
    }
}

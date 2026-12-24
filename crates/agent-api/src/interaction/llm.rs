//! The staff draft playground's backend: an OpenAI-compatible `POST {url}/chat/completions` with `stream: true` (the
//! in-cluster `inference-router`). D109 (KH T6): it never answers a customer party — those are B4 runtime turns
//! (crate::interaction::respond); it is constructed only in crate::interaction (`from_config`, `client_for`).
//!
//! - Tenants: a platform-hosted model is not for production. It serves ONLY the allow-listed test tenants
//!   (`INTERACTION_LLM_TENANTS`); any other tenant gets [`BackendError::NotConfigured`] (409 `provider_not_configured`)
//!   before any upstream call, until B3 tenant providers resolve per tenant.
//! - Messages: one `system` message (the request's instructions, else "You are the assistant for job {job_key}."),
//!   then the input in order, each message's parts joined by newlines (data parts as compact JSON).
//! - The answer is read as server-sent events: each `data:` line's `choices[0].delta.content` is a
//!   [`BackendEvent::Delta`]; the `usage` chunk (asked for with `stream_options.include_usage`) and `[DONE]` end it with
//!   [`BackendEvent::Done`]. A body that ends cleanly without `[DONE]` is done too.
//! - A transport failure before any answer is [`BackendError::Unavailable`]; a non-2xx status, an error chunk, a
//!   malformed chunk or a body cut mid-way is [`BackendError::Upstream`].
//! - **A consumer that disconnects does not cancel the call.** The upstream request is owned by its own task and is
//!   read to the terminal chunk even after the SSE stream is dropped, so the inference-router completes the call and
//!   books its usage; only then does the task end. See [`drive`].
//!
//! The call is counted as upstream `inference_router` / `chat_completions` (crate::observability::upstream_http). No
//! message text, party or metadata is logged: only statuses.
use std::collections::{HashSet, VecDeque};

use futures_util::StreamExt;
use futures_util::stream::{self, BoxStream};
use serde_json::{Value, json};

use super::backend::InteractionBackend;
use super::model::{BackendError, BackendEvent, InteractionRequest, Usage};
use crate::config::InteractionLlmConfig;

/// The system message when the request carries no instructions; `{job_key}` is replaced.
pub const DEFAULT_INSTRUCTIONS: &str = "You are the assistant for job {job_key}.";

pub struct LlmPassthrough {
    /// A client of its own: the shared one's 10 s timeout would cut every long answer.
    pub http: reqwest::Client,
    /// The service base URL, without a trailing slash (`…/v1`); the request path comes from the
    /// contract format definition through `services::formats::chat_url`.
    pub url: String,
    /// The service `api_format` (`openai_chat`, `inference_router`, `anthropic_messages`,
    /// `google_generate_content`).
    pub api_format: String,
    pub token: String,
    pub model: String,
    /// With `{job_key}` replaced by the job's key.
    pub default_instructions: String,
    /// The only tenants served; everyone else is [`BackendError::NotConfigured`].
    pub tenants: HashSet<uuid::Uuid>,
    /// Send the request's tenant as `X-Effective-Tenant-Id` (crate::providers::llm::ResolvedLlm::effective_tenant),
    /// with the rest of the router identity (crate::providers::llm::router_identity_headers): the platform-hosted
    /// model only, never a tenant's own provider.
    pub effective_tenant: bool,
    /// The `X-Actor-Id` of those calls (agent's service account, `SERVICE_ACTOR_ID`); sent only with
    /// [`Self::effective_tenant`].
    pub actor: Option<uuid::Uuid>,
}

impl std::fmt::Debug for LlmPassthrough {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("LlmPassthrough")
            .field("url", &self.url)
            .field("api_format", &self.api_format)
            .field("token", &"[redacted]")
            .field("model", &self.model)
            .field("tenants", &self.tenants.len())
            .field("effective_tenant", &self.effective_tenant)
            .field("actor", &self.actor)
            .finish()
    }
}

impl LlmPassthrough {
    /// From the config: a client bounded by `INTERACTION_LLM_TIMEOUT_S` (connect: 5 s). The configured URL is the
    /// platform-hosted model, so each call names its tenant and the router identity, `actor` (`SERVICE_ACTOR_ID`) as
    /// its `X-Actor-Id`.
    pub fn from_config(
        c: &InteractionLlmConfig,
        actor: Option<uuid::Uuid>,
    ) -> anyhow::Result<Self> {
        let http = reqwest::Client::builder()
            .connect_timeout(std::time::Duration::from_secs(5))
            .timeout(std::time::Duration::from_secs(c.timeout_s))
            .build()?;
        Ok(Self {
            http,
            url: c.url.clone(),
            api_format: "openai_chat".into(),
            token: c.token.clone(),
            model: c.model.clone(),
            default_instructions: DEFAULT_INSTRUCTIONS.into(),
            tenants: c.tenants.iter().copied().collect(),
            effective_tenant: true,
            actor,
        })
    }

    /// The request URL of one call from the shared format adapter.
    pub fn request_url(&self) -> String {
        crate::services::formats::chat_url(&self.url, &self.api_format, &self.model)
            .unwrap_or_else(|| crate::services::formats::join_url(&self.url, "/chat/completions"))
    }

    /// The wire body for `req`, encoded by the shared format adapter.
    pub fn body(&self, req: &InteractionRequest) -> Value {
        let system = req
            .instructions
            .clone()
            .unwrap_or_else(|| self.default_instructions.replace("{job_key}", &req.job_key));
        let mut messages = vec![json!({"role": "system", "content": system})];
        messages.extend(
            req.input
                .iter()
                .map(|m| json!({"role": m.role.as_str(), "content": m.joined()})),
        );
        let mut body = json!({
            "model": self.model,
            "messages": messages,
            "stream": true,
        });
        if matches!(self.api_format.as_str(), "openai_chat" | "inference_router") {
            body["stream_options"] = json!({"include_usage": true});
        }
        crate::services::formats::encode_chat_body(&self.api_format, &body)
    }
}

impl InteractionBackend for LlmPassthrough {
    fn respond(
        &self,
        req: InteractionRequest,
    ) -> BoxStream<'static, Result<BackendEvent, BackendError>> {
        if !self.tenants.contains(&req.tenant) {
            return stream::once(async {
                Err(BackendError::NotConfigured(
                    "the tenant is not on INTERACTION_LLM_TENANTS".into(),
                ))
            })
            .boxed();
        }
        let mut call = self.http.post(self.request_url());
        call = crate::services::formats::apply_auth(call, &self.api_format, Some(&self.token));
        if matches!(self.api_format.as_str(), "openai_chat" | "inference_router") {
            call = call.header(reqwest::header::ACCEPT, "text/event-stream");
        }
        call = call.json(&self.body(&req));
        if self.effective_tenant {
            for (k, v) in crate::providers::llm::router_identity_headers(req.tenant, self.actor) {
                call = call.header(k, v);
            }
        }
        // The call runs in its OWN task, not inside the returned stream. A staff-playground
        // consumer that disconnects mid-generation drops that stream; when the call lived in it,
        // the drop cancelled the upstream request, and the inference-router then aborted a vLLM
        // generation it had already prefilled — tokens that count on the backend and reach no
        // cost event (measured 2026-11-18: ~82k-token prefills, `0 DC downstream_remote_disconnect`
        // at the gateway, `LocalLlmMeteringCoverageLow` at 0.32). The task keeps reading to the
        // terminal chunk after the consumer leaves; the router completes the call and books it.
        let (tx, rx) = tokio::sync::mpsc::channel(STREAM_BUFFER);
        let format = self.api_format.clone();
        tokio::spawn(async move { drive(call, tx, format).await });
        stream::unfold(
            rx,
            |mut rx| async move { rx.recv().await.map(|ev| (ev, rx)) },
        )
        .boxed()
    }
}

/// How many parsed events may sit between the upstream task and a slow consumer. Small on
/// purpose: the channel is backpressure, not a buffer — the upstream reads at the consumer's pace
/// while it is present, and only the DRAIN path (consumer gone) runs unthrottled to the end.
const STREAM_BUFFER: usize = 64;

/// Read the upstream call to completion, delivering every event to `tx`.
///
/// A closed channel (the consumer disconnected) is NOT a reason to stop: the remaining chunks are
/// read and discarded so the upstream request finishes and its usage is booked. Errors are sent
/// like any other event; the loop ends only when the reader reaches its terminal phase.
async fn drive(
    call: reqwest::RequestBuilder,
    tx: tokio::sync::mpsc::Sender<Result<BackendEvent, BackendError>>,
    format: String,
) {
    let mut phase = Phase::Connect(Box::new(call));
    loop {
        let Some((event, next)) = step(phase, &format).await else {
            return;
        };
        // `send` fails only when the consumer is gone; the drain continues either way.
        let _ = tx.send(event).await;
        phase = next;
    }
}

enum Phase {
    Connect(Box<reqwest::RequestBuilder>),
    Read(Box<Reader>),
    Queued(VecDeque<Result<BackendEvent, BackendError>>),
    End,
}

fn is_event_stream(resp: &reqwest::Response) -> bool {
    resp.headers()
        .get(reqwest::header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .is_some_and(|v| v.to_ascii_lowercase().contains("text/event-stream"))
}

/// The events of a non-streaming JSON answer, decoded by the shared format adapter.
async fn json_events(
    resp: reqwest::Response,
    format: &str,
) -> VecDeque<Result<BackendEvent, BackendError>> {
    let mut queue = VecDeque::new();
    match resp.bytes().await {
        Err(e) => {
            tracing::warn!(error = %e, "interaction_llm_body");
            queue.push_back(Err(BackendError::Unavailable(
                "the model endpoint is unreachable".into(),
            )));
        }
        Ok(bytes) => match serde_json::from_slice::<Value>(&bytes) {
            Err(_) => queue.push_back(Err(BackendError::Upstream(
                "the model sent a malformed body".into(),
            ))),
            Ok(v) => {
                if !v["error"].is_null() {
                    queue.push_back(Err(BackendError::Upstream(
                        "the model sent an error body".into(),
                    )));
                } else {
                    let decoded = crate::services::formats::decode_chat_response(format, v);
                    let content = decoded["choices"][0]["message"]["content"]
                        .as_str()
                        .unwrap_or_default();
                    if !content.is_empty() {
                        queue.push_back(Ok(BackendEvent::Delta(content.to_string())));
                    }
                    let tokens = |k: &str| decoded["usage"][k].as_u64();
                    let usage = match (tokens("prompt_tokens"), tokens("completion_tokens")) {
                        (Some(i), Some(o)) => Some(Usage {
                            input_tokens: u32::try_from(i).unwrap_or(u32::MAX),
                            output_tokens: u32::try_from(o).unwrap_or(u32::MAX),
                        }),
                        _ => None,
                    };
                    queue.push_back(Ok(BackendEvent::Done {
                        usage,
                        citations: Vec::new(),
                        retry_after_s: None,
                    }));
                }
            }
        },
    }
    queue
}

/// One step of the stream: connect, then read chunks until an event is ready.
async fn step(
    mut phase: Phase,
    format: &str,
) -> Option<(Result<BackendEvent, BackendError>, Phase)> {
    loop {
        match phase {
            Phase::Connect(call) => {
                // Retry only the FIRST byte: a shed 503 or an upstream 429/5xx before anything
                // was read is safe to replay (the router books no generation it never started),
                // while a read timeout or a reset after the first byte may already have been
                // served and paid for. `try_clone` is what makes a per-attempt request possible;
                // a non-cloneable body (never produced here — `.json()` is bytes) sends once.
                let sent = if (*call).try_clone().is_some() {
                    crate::providers::llm::send_with_transient_retry(|| {
                        let request = (*call)
                            .try_clone()
                            .expect("a cloneable request stays cloneable");
                        crate::observability::upstream_http(
                            "inference_router",
                            "chat_completions".into(),
                            request.send(),
                        )
                    })
                    .await
                } else {
                    crate::observability::upstream_http(
                        "inference_router",
                        "chat_completions".into(),
                        (*call).send(),
                    )
                    .await
                };
                match sent {
                    Err(e) => {
                        tracing::warn!(error = %e, "interaction_llm_unreachable");
                        let e =
                            BackendError::Unavailable("the model endpoint is unreachable".into());
                        return Some((Err(e), Phase::End));
                    }
                    Ok(r) if !r.status().is_success() => {
                        let status = r.status().as_u16();
                        tracing::warn!(status, "interaction_llm_status");
                        return Some((
                            Err(BackendError::Upstream(format!("status {status}"))),
                            Phase::End,
                        ));
                    }
                    Ok(r) if is_event_stream(&r) => {
                        phase = Phase::Read(Box::new(Reader::new(r, format.to_string())))
                    }
                    Ok(r) => phase = Phase::Queued(json_events(r, format).await),
                }
            }
            Phase::Queued(mut queue) => {
                let ev = queue.pop_front()?;
                let last = !matches!(ev, Ok(BackendEvent::Delta(_)));
                return Some((
                    ev,
                    if last {
                        Phase::End
                    } else {
                        Phase::Queued(queue)
                    },
                ));
            }
            Phase::Read(mut rd) => {
                if let Some(ev) = rd.queue.pop_front() {
                    let last = !matches!(ev, Ok(BackendEvent::Delta(_)));
                    return Some((ev, if last { Phase::End } else { Phase::Read(rd) }));
                }
                match rd.resp.chunk().await {
                    Ok(Some(bytes)) => rd.feed(&bytes),
                    Ok(None) => {
                        // a final line without its newline, then done
                        let rest = std::mem::take(&mut rd.buf);
                        rd.line(&rest);
                        rd.finish();
                    }
                    Err(e) => {
                        tracing::warn!(error = %e, "interaction_llm_stream_cut");
                        rd.fail("the model stream was cut");
                    }
                }
                phase = Phase::Read(rd);
            }
            Phase::End => return None,
        }
    }
}

/// Server-sent-event lines → events.
struct Reader {
    resp: reqwest::Response,
    buf: Vec<u8>,
    format: String,
    usage: Option<Usage>,
    queue: VecDeque<Result<BackendEvent, BackendError>>,
    /// `Done` or an error is queued: later lines are ignored.
    ended: bool,
}

impl Reader {
    fn new(resp: reqwest::Response, format: String) -> Self {
        Self {
            resp,
            buf: Vec::new(),
            format,
            usage: None,
            queue: VecDeque::new(),
            ended: false,
        }
    }

    fn feed(&mut self, bytes: &[u8]) {
        self.buf.extend_from_slice(bytes);
        while let Some(i) = self.buf.iter().position(|b| *b == b'\n') {
            let line: Vec<u8> = self.buf.drain(..=i).collect();
            self.line(&line);
        }
    }

    fn line(&mut self, raw: &[u8]) {
        if self.ended {
            return;
        }
        let Ok(line) = std::str::from_utf8(raw) else {
            return self.fail("the model sent a line that is not UTF-8");
        };
        let Some(data) = line.trim_end_matches(['\r', '\n']).strip_prefix("data:") else {
            return; // `event:`, `id:`, comments and blank separators
        };
        let data = data.trim();
        if data == "[DONE]" {
            return self.finish();
        }
        match parse_stream_chunk(&self.format, data) {
            Ok(chunk) => {
                if chunk.input_tokens.is_some() || chunk.output_tokens.is_some() {
                    let cur = self.usage.unwrap_or(Usage {
                        input_tokens: 0,
                        output_tokens: 0,
                    });
                    let input = chunk
                        .input_tokens
                        .map(|n| u32::try_from(n).unwrap_or(u32::MAX))
                        .unwrap_or(cur.input_tokens);
                    let output = chunk
                        .output_tokens
                        .map(|n| u32::try_from(n).unwrap_or(u32::MAX))
                        .unwrap_or(cur.output_tokens);
                    self.usage = Some(Usage {
                        input_tokens: input,
                        output_tokens: output,
                    });
                }
                if let Some(d) = chunk.text.filter(|d| !d.is_empty()) {
                    self.queue.push_back(Ok(BackendEvent::Delta(d)));
                }
                if chunk.done {
                    self.finish();
                }
            }
            Err(why) => self.fail(why),
        }
    }

    fn finish(&mut self) {
        if !self.ended {
            self.ended = true;
            self.queue.push_back(Ok(BackendEvent::Done {
                usage: self.usage,
                citations: Vec::new(),
                retry_after_s: None,
            }));
        }
    }

    fn fail(&mut self, why: &str) {
        if !self.ended {
            self.ended = true;
            self.queue
                .push_back(Err(BackendError::Upstream(why.into())));
        }
    }
}

/// What one `chat.completion.chunk` carries.
#[derive(Debug, PartialEq)]
struct Chunk {
    delta: Option<String>,
    usage: Option<Usage>,
}

fn parse_stream_chunk(
    format: &str,
    data: &str,
) -> Result<crate::services::formats::StreamChunk, &'static str> {
    if matches!(format, "openai_chat" | "inference_router") {
        let c = parse_chunk(data)?;
        return Ok(crate::services::formats::StreamChunk {
            text: c.delta,
            input_tokens: c.usage.map(|u| u64::from(u.input_tokens)),
            output_tokens: c.usage.map(|u| u64::from(u.output_tokens)),
            done: false,
            error: false,
        });
    }
    let v: Value = serde_json::from_str(data).map_err(|_| "the model sent a malformed chunk")?;
    let chunk = crate::services::formats::decode_stream_chunk(format, &v);
    if chunk.error {
        return Err("the model sent an error chunk");
    }
    Ok(chunk)
}

fn parse_chunk(data: &str) -> Result<Chunk, &'static str> {
    let v: Value = serde_json::from_str(data).map_err(|_| "the model sent a malformed chunk")?;
    if !v["error"].is_null() {
        return Err("the model sent an error chunk");
    }
    let delta = v["choices"][0]["delta"]["content"]
        .as_str()
        .map(str::to_string);
    let tokens = |k: &str| {
        v["usage"][k]
            .as_u64()
            .map(|n| u32::try_from(n).unwrap_or(u32::MAX))
    };
    let usage = match (tokens("prompt_tokens"), tokens("completion_tokens")) {
        (Some(input_tokens), Some(output_tokens)) => Some(Usage {
            input_tokens,
            output_tokens,
        }),
        _ => None,
    };
    Ok(Chunk { delta, usage })
}

#[cfg(test)]
mod tests {
    use std::sync::{Arc, Mutex};

    use axum::Router;
    use axum::http::{HeaderMap, StatusCode};
    use axum::response::IntoResponse;
    use axum::routing::post;

    use super::*;
    use crate::interaction::backend::collect;
    use crate::interaction::model::{Message, Part, Role, Scope};

    fn llm(url: &str) -> LlmPassthrough {
        LlmPassthrough::from_config(
            &InteractionLlmConfig {
                url: url.into(),
                token: "tok-1".into(),
                model: "local-llm".into(),
                timeout_s: 10,
                tenants: vec![uuid::Uuid::nil()],
            },
            Some(SERVICE_ACTOR),
        )
        .unwrap()
    }

    /// agent's service account (`SERVICE_ACTOR_ID`) in these tests.
    const SERVICE_ACTOR: uuid::Uuid =
        uuid::Uuid::from_u128(0x0195_f48b_d000_7000_8000_0000_0000_00aa);

    fn req() -> InteractionRequest {
        InteractionRequest::new(
            &Scope {
                tenant: uuid::Uuid::nil(),
                job_id: uuid::Uuid::nil(),
                job_key: "faq_agent".into(),
            },
            vec![
                Message::text(Role::User, "hi"),
                Message::text(Role::Assistant, "hello"),
                Message {
                    role: Role::User,
                    parts: vec![Part::Text("order".into()), Part::Data(json!({"id": 7}))],
                },
            ],
        )
    }

    #[test]
    fn body_maps_instructions_and_parts() {
        let l = llm("http://x");
        let b = l.body(&req());
        assert_eq!(b["model"], "local-llm");
        assert_eq!(b["stream"], true);
        assert_eq!(b["stream_options"]["include_usage"], true);
        assert_eq!(
            b["messages"],
            json!([
                {"role": "system", "content": "You are the assistant for job faq_agent."},
                {"role": "user", "content": "hi"},
                {"role": "assistant", "content": "hello"},
                {"role": "user", "content": "order\n{\"id\":7}"},
            ])
        );
        let mut r = req();
        r.instructions = Some("Be brief.".into());
        assert_eq!(l.body(&r)["messages"][0]["content"], "Be brief.");
    }

    #[tokio::test]
    async fn anthropic_and_google_formats_use_the_shared_adapter() {
        #[derive(Default)]
        struct Seen {
            key: Option<String>,
            version: Option<String>,
            body: Option<Value>,
        }
        let seen = Arc::new(Mutex::new(Seen::default()));
        let s2 = seen.clone();
        let app = Router::new()
            .route(
                "/v1/messages",
                post(move |h: HeaderMap, axum::Json(body): axum::Json<Value>| {
                    let seen = s2.clone();
                    async move {
                        let get =
                            |k: &str| h.get(k).and_then(|v| v.to_str().ok()).map(str::to_string);
                        let mut g = seen.lock().unwrap();
                        g.key = get("x-api-key");
                        g.version = get("anthropic-version");
                        g.body = Some(body);
                        axum::Json(json!({
                            "content": [{"type": "text", "text": "ok"}],
                            "stop_reason": "end_turn",
                            "usage": {"input_tokens": 2, "output_tokens": 1}
                        }))
                    }
                }),
            )
            .route(
                "/v1beta/models/gemini-test:generateContent",
                post(
                    |h: HeaderMap, axum::Json(body): axum::Json<Value>| async move {
                        assert_eq!(
                            h.get("x-goog-api-key").and_then(|v| v.to_str().ok()),
                            Some("tok-g")
                        );
                        assert!(body.get("contents").is_some());
                        axum::Json(json!({
                            "candidates": [{"content": {"parts": [{"text": "hello"}]},
                                            "finishReason": "STOP"}],
                            "usageMetadata": {"promptTokenCount": 3, "candidatesTokenCount": 2}
                        }))
                    },
                ),
            );
        let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = l.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(l, app).await.unwrap() });

        let mut a = llm(&format!("http://{addr}/v1"));
        a.api_format = "anthropic_messages".into();
        a.token = "tok-a".into();
        a.model = "claude-test".into();
        let r = collect(a.respond(req())).await.unwrap();
        assert_eq!(
            (r.text.as_str(), r.usage),
            (
                "ok",
                Some(Usage {
                    input_tokens: 2,
                    output_tokens: 1
                })
            )
        );
        {
            let g = seen.lock().unwrap();
            assert_eq!(g.key.as_deref(), Some("tok-a"));
            assert_eq!(g.version.as_deref(), Some("2023-06-01"));
            let b = g.body.as_ref().unwrap();
            assert_eq!(b["messages"][0], json!({"role": "user", "content": "hi"}));
            assert!(b["system"].is_string());
            assert_eq!(b["stream"], true);
        }

        let mut g = llm(&format!("http://{addr}"));
        g.api_format = "google_generate_content".into();
        g.token = "tok-g".into();
        g.model = "gemini-test".into();
        let r = collect(g.respond(req())).await.unwrap();
        assert_eq!(
            (r.text.as_str(), r.usage),
            (
                "hello",
                Some(Usage {
                    input_tokens: 3,
                    output_tokens: 2
                })
            )
        );
    }

    #[test]
    fn chunks() {
        assert_eq!(
            parse_chunk(r#"{"choices":[{"delta":{"content":"Hi"}}]}"#).unwrap(),
            Chunk {
                delta: Some("Hi".into()),
                usage: None
            }
        );
        assert_eq!(
            parse_chunk(r#"{"choices":[],"usage":{"prompt_tokens":3,"completion_tokens":2}}"#)
                .unwrap()
                .usage,
            Some(Usage {
                input_tokens: 3,
                output_tokens: 2
            })
        );
        assert!(parse_chunk("{nope").is_err());
        assert!(parse_chunk(r#"{"error":{"message":"x"}}"#).is_err());
    }

    /// What the fake upstream saw.
    #[derive(Default)]
    struct Seen {
        auth: Option<String>,
        effective_tenant: Option<String>,
        app: Option<String>,
        project: Option<String>,
        actor: Option<String>,
        body: Option<Value>,
        requests: usize,
    }

    async fn upstream(status: StatusCode, sse: &'static str) -> (String, Arc<Mutex<Seen>>) {
        let seen = Arc::new(Mutex::new(Seen::default()));
        let s2 = seen.clone();
        let app = Router::new().route(
            "/v1/chat/completions",
            post(move |h: HeaderMap, body: axum::Json<Value>| {
                let seen = s2.clone();
                async move {
                    let mut g = seen.lock().unwrap();
                    g.requests += 1;
                    g.auth = h
                        .get("authorization")
                        .and_then(|v| v.to_str().ok())
                        .map(String::from);
                    let get = |k: &str| h.get(k).and_then(|v| v.to_str().ok()).map(String::from);
                    g.effective_tenant = get("x-effective-tenant-id");
                    g.app = get("x-app-id");
                    g.project = get("x-project-id");
                    g.actor = get("x-actor-id");
                    g.body = Some(body.0);
                    (status, [("content-type", "text/event-stream")], sse).into_response()
                }
            }),
        );
        let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = l.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(l, app).await.unwrap() });
        (format!("http://{addr}/v1"), seen)
    }

    const SSE: &str = "data: {\"choices\":[{\"delta\":{\"role\":\"assistant\"}}]}\n\n\
        data: {\"choices\":[{\"delta\":{\"content\":\"Hel\"}}]}\n\n\
        : keep-alive\n\n\
        data: {\"choices\":[{\"delta\":{\"content\":\"lo\"},\"finish_reason\":\"stop\"}]}\r\n\r\n\
        data: {\"choices\":[],\"usage\":{\"prompt_tokens\":3,\"completion_tokens\":2,\"total_tokens\":5}}\n\n\
        data: [DONE]\n\n";

    #[tokio::test]
    async fn streams_deltas_and_usage_from_an_openai_compatible_upstream() {
        let (url, seen) = upstream(StatusCode::OK, SSE).await;
        let events: Vec<_> = llm(&url).respond(req()).collect().await;
        assert_eq!(
            events,
            vec![
                Ok(BackendEvent::Delta("Hel".into())),
                Ok(BackendEvent::Delta("lo".into())),
                Ok(BackendEvent::Done {
                    usage: Some(Usage {
                        input_tokens: 3,
                        output_tokens: 2
                    }),
                    citations: Vec::new(),
                    retry_after_s: None,
                }),
            ]
        );
        let g = seen.lock().unwrap();
        assert_eq!(g.auth.as_deref(), Some("Bearer tok-1"));
        let body = g.body.as_ref().unwrap();
        assert_eq!(body["model"], "local-llm");
        assert_eq!(
            body["messages"][1],
            json!({"role": "user", "content": "hi"})
        );
        assert_eq!(body["messages"].as_array().unwrap().len(), 4);
    }

    /// An upstream that answers the given statuses in order, then 200 + [`SSE`]; counts requests.
    async fn upstream_sequence(
        statuses: Vec<StatusCode>,
    ) -> (String, Arc<std::sync::atomic::AtomicUsize>) {
        use std::collections::VecDeque;
        use std::sync::atomic::{AtomicUsize, Ordering};

        let requests = Arc::new(AtomicUsize::new(0));
        let plan = Arc::new(Mutex::new(VecDeque::from(statuses)));
        let counter = requests.clone();
        let app = Router::new().route(
            "/v1/chat/completions",
            post(move |_body: axum::Json<Value>| {
                let counter = counter.clone();
                let plan = plan.clone();
                async move {
                    counter.fetch_add(1, Ordering::SeqCst);
                    let status = plan
                        .lock()
                        .expect("status plan")
                        .pop_front()
                        .unwrap_or(StatusCode::OK);
                    (status, [("content-type", "text/event-stream")], SSE).into_response()
                }
            }),
        );
        let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = l.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(l, app).await.unwrap() });
        (format!("http://{addr}/v1"), requests)
    }

    #[tokio::test]
    async fn a_pre_first_byte_503_is_retried_and_the_stream_still_arrives() {
        let (url, requests) = upstream_sequence(vec![StatusCode::SERVICE_UNAVAILABLE]).await;
        let r = collect(llm(&url).respond(req())).await.unwrap();
        assert_eq!(r.text, "Hello");
        assert_eq!(
            requests.load(std::sync::atomic::Ordering::SeqCst),
            2,
            "one shed attempt and one served attempt"
        );
    }

    #[tokio::test]
    async fn a_client_error_is_never_retried() {
        let (url, requests) = upstream_sequence(vec![StatusCode::BAD_REQUEST]).await;
        let events: Vec<_> = llm(&url).respond(req()).collect().await;
        assert!(
            matches!(events.as_slice(), [Err(BackendError::Upstream(m))] if m == "status 400"),
            "{events:?}"
        );
        assert_eq!(
            requests.load(std::sync::atomic::Ordering::SeqCst),
            1,
            "a 4xx is the request's own fault"
        );
    }

    #[tokio::test]
    async fn a_stream_cut_after_the_first_byte_is_never_re_requested() {
        use std::sync::atomic::{AtomicUsize, Ordering};

        let requests = Arc::new(AtomicUsize::new(0));
        let counter = requests.clone();
        let app = Router::new().route(
            "/v1/chat/completions",
            post(move |_body: axum::Json<Value>| {
                let counter = counter.clone();
                async move {
                    counter.fetch_add(1, Ordering::SeqCst);
                    // A delay per step: hyper must flush the headers and the first chunk before
                    // the cut, so the client sees a cut STREAM, not an unreachable endpoint.
                    let body = axum::body::Body::from_stream(futures_util::stream::unfold(
                        0u8,
                        |step| async move {
                            match step {
                                0 => {
                                    tokio::time::sleep(std::time::Duration::from_millis(50)).await;
                                    Some((
                                        Ok::<_, std::io::Error>(axum::body::Bytes::from_static(
                                            b"data: {\"choices\":[{\"delta\":{\"content\":\"Hi\"}}]}\n\n",
                                        )),
                                        1,
                                    ))
                                }
                                1 => {
                                    tokio::time::sleep(std::time::Duration::from_millis(50)).await;
                                    Some((
                                        Err(std::io::Error::new(
                                            std::io::ErrorKind::ConnectionReset,
                                            "cut mid-stream",
                                        )),
                                        2,
                                    ))
                                }
                                _ => None,
                            }
                        },
                    ));
                    (
                        StatusCode::OK,
                        [("content-type", "text/event-stream")],
                        body,
                    )
                        .into_response()
                }
            }),
        );
        let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = l.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(l, app).await.unwrap() });

        let events: Vec<_> = llm(&format!("http://{addr}/v1"))
            .respond(req())
            .collect()
            .await;
        assert!(
            events
                .iter()
                .any(|e| matches!(e, Ok(BackendEvent::Delta(d)) if d == "Hi")),
            "{events:?}"
        );
        assert!(
            matches!(events.last(), Some(Err(BackendError::Upstream(_)))),
            "the cut is reported, never retried: {events:?}"
        );
        assert_eq!(
            requests.load(Ordering::SeqCst),
            1,
            "the request was already delivered and may have been billed"
        );
    }

    #[tokio::test]
    async fn only_listed_tenants_reach_the_upstream() {
        let (url, seen) = upstream(StatusCode::OK, SSE).await;
        let mut stranger = req();
        stranger.tenant = uuid::Uuid::new_v4();
        let events: Vec<_> = llm(&url).respond(stranger).collect().await;
        assert!(
            matches!(events.as_slice(), [Err(BackendError::NotConfigured(_))]),
            "{events:?}"
        );
        assert_eq!(seen.lock().unwrap().requests, 0, "no upstream call");
        let r = collect(llm(&url).respond(req())).await.unwrap();
        assert_eq!(r.text, "Hello");
        assert_eq!(seen.lock().unwrap().requests, 1);
    }

    #[tokio::test]
    async fn the_platform_model_is_told_the_tenant_and_a_tenant_provider_is_not() {
        let (url, seen) = upstream(StatusCode::OK, SSE).await;
        collect(llm(&url).respond(req())).await.unwrap();
        assert_eq!(
            seen.lock().unwrap().effective_tenant.as_deref(),
            Some(uuid::Uuid::nil().to_string().as_str())
        );
        let (url, seen) = upstream(StatusCode::OK, SSE).await;
        let mut byo = llm(&url);
        byo.effective_tenant = false;
        collect(byo.respond(req())).await.unwrap();
        let g = seen.lock().unwrap();
        assert_eq!(g.requests, 1);
        assert_eq!(g.effective_tenant, None);
    }

    // Guards `respond`'s `router_identity_headers` loop: the platform model gets the whole caller identity (the
    // inference-router 400s a call without X-App-Id / X-Project-Id once it enforces), a tenant provider none of it.
    #[tokio::test]
    async fn the_platform_model_gets_the_router_identity_and_a_tenant_provider_gets_none() {
        let tenant = uuid::Uuid::nil();
        let (url, seen) = upstream(StatusCode::OK, SSE).await;
        collect(llm(&url).respond(req())).await.unwrap();
        {
            let g = seen.lock().unwrap();
            assert_eq!(g.app.as_deref(), Some("agent"));
            assert_eq!(
                g.project.as_deref(),
                Some(
                    crate::providers::llm::tenant_level_project_id(tenant)
                        .to_string()
                        .as_str()
                )
            );
            assert_eq!(g.actor.as_deref(), Some(SERVICE_ACTOR.to_string().as_str()));
        }
        // no SERVICE_ACTOR_ID: the actor header is omitted, never invented
        let (url, seen) = upstream(StatusCode::OK, SSE).await;
        let mut anonymous = llm(&url);
        anonymous.actor = None;
        collect(anonymous.respond(req())).await.unwrap();
        {
            let g = seen.lock().unwrap();
            assert_eq!(g.app.as_deref(), Some("agent"));
            assert_eq!(g.actor, None);
        }
        let (url, seen) = upstream(StatusCode::OK, SSE).await;
        let mut byo = llm(&url);
        byo.effective_tenant = false;
        collect(byo.respond(req())).await.unwrap();
        let g = seen.lock().unwrap();
        assert_eq!(g.requests, 1);
        assert_eq!(
            (&g.effective_tenant, &g.app, &g.project, &g.actor),
            (&None, &None, &None, &None)
        );
    }

    #[tokio::test]
    async fn a_body_without_done_still_completes() {
        let (url, _) = upstream(
            StatusCode::OK,
            "data: {\"choices\":[{\"delta\":{\"content\":\"ok\"}}]}",
        )
        .await;
        let r = collect(llm(&url).respond(req())).await.unwrap();
        assert_eq!((r.text.as_str(), r.usage), ("ok", None));
    }

    #[tokio::test]
    async fn non_2xx_is_upstream_and_unreachable_is_unavailable() {
        let (url, _) = upstream(StatusCode::INTERNAL_SERVER_ERROR, "boom").await;
        assert_eq!(
            collect(llm(&url).respond(req())).await,
            Err(BackendError::Upstream("status 500".into()))
        );
        let (url, _) = upstream(StatusCode::OK, "data: {nope\n\n").await;
        assert!(matches!(
            collect(llm(&url).respond(req())).await,
            Err(BackendError::Upstream(_))
        ));
        // the discard port: connection refused
        assert!(matches!(
            collect(llm("http://127.0.0.1:9/v1").respond(req())).await,
            Err(BackendError::Unavailable(_))
        ));
    }

    /// What the slow fake's body recorded about its own life.
    #[derive(Default)]
    struct TailSeen {
        /// The final chunk was produced: the body was read to the end.
        finished: std::sync::atomic::AtomicBool,
        /// The body was dropped before its final chunk: the client stopped reading.
        dropped: std::sync::atomic::AtomicBool,
    }

    /// The fake's SSE body: the first chunk immediately, then one chunk per `gap`. Drop detection
    /// is the point — a cancelled request drops this stream early.
    struct SlowBody {
        chunks: std::collections::VecDeque<axum::body::Bytes>,
        ready_at: Option<tokio::time::Instant>,
        gap: std::time::Duration,
        finished: bool,
        seen: Arc<TailSeen>,
    }

    impl futures_util::Stream for SlowBody {
        type Item = Result<axum::body::Bytes, std::io::Error>;

        fn poll_next(
            mut self: std::pin::Pin<&mut Self>,
            cx: &mut std::task::Context<'_>,
        ) -> std::task::Poll<Option<Self::Item>> {
            use std::sync::atomic::Ordering;
            if let Some(at) = self.ready_at {
                let now = tokio::time::Instant::now();
                if now < at {
                    let waker = cx.waker().clone();
                    tokio::spawn(async move {
                        tokio::time::sleep_until(at).await;
                        waker.wake();
                    });
                    return std::task::Poll::Pending;
                }
                self.ready_at = None;
            }
            let Some(chunk) = self.chunks.pop_front() else {
                return std::task::Poll::Ready(None);
            };
            if self.chunks.is_empty() {
                self.finished = true;
                self.seen.finished.store(true, Ordering::SeqCst);
            }
            self.ready_at = Some(tokio::time::Instant::now() + self.gap);
            std::task::Poll::Ready(Some(Ok(chunk)))
        }
    }

    impl Drop for SlowBody {
        fn drop(&mut self) {
            use std::sync::atomic::Ordering;
            if !self.finished {
                self.seen.dropped.store(true, Ordering::SeqCst);
            }
        }
    }

    /// A fake upstream whose SSE body is spread over several chunks with delays.
    async fn slow_upstream(seen: Arc<TailSeen>) -> String {
        let app = Router::new().route(
            "/v1/chat/completions",
            post(move || {
                let seen = seen.clone();
                async move {
                    let chunks: std::collections::VecDeque<axum::body::Bytes> = [
                        "data: {\"choices\":[{\"delta\":{\"content\":\"Hel\"}}]}\n\n",
                        "data: {\"choices\":[{\"delta\":{\"content\":\"lo\"},\"finish_reason\":\"stop\"}]}\n\n",
                        "data: {\"choices\":[],\"usage\":{\"prompt_tokens\":3,\"completion_tokens\":2}}\n\n",
                        "data: [DONE]\n\n",
                    ]
                    .into_iter()
                    .map(|s| axum::body::Bytes::from_static(s.as_bytes()))
                    .collect();
                    let body = SlowBody {
                        chunks,
                        ready_at: None,
                        gap: std::time::Duration::from_millis(40),
                        finished: false,
                        seen,
                    };
                    (
                        [(axum::http::header::CONTENT_TYPE, "text/event-stream")],
                        axum::body::Body::from_stream(body),
                    )
                        .into_response()
                }
            }),
        );
        let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = l.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(l, app).await.unwrap() });
        format!("http://{addr}/v1")
    }

    /// The staff playground's consumer goes away mid-generation. The upstream body must still be
    /// read to its terminal chunk, otherwise the router aborts a prefill it has already billed and
    /// those tokens reach no cost event (`0 DC downstream_remote_disconnect`, 2026-11-18).
    #[tokio::test]
    async fn a_consumer_that_disconnects_does_not_cancel_the_upstream_call() {
        use std::sync::atomic::Ordering;
        let seen = Arc::new(TailSeen::default());
        let url = slow_upstream(seen.clone()).await;
        let mut events = llm(&url).respond(req());
        let first = events.next().await;
        assert!(
            matches!(first, Some(Ok(BackendEvent::Delta(_)))),
            "the first delta must arrive before the consumer leaves: {first:?}"
        );
        drop(events);
        // Long enough for the drain to pass the remaining three chunks (3 x 40 ms) and finish.
        tokio::time::sleep(std::time::Duration::from_millis(400)).await;
        assert!(
            seen.finished.load(Ordering::SeqCst),
            "the upstream body must be read to its terminal chunk after the consumer left"
        );
        assert!(
            !seen.dropped.load(Ordering::SeqCst),
            "the upstream body was dropped early: the call was cancelled"
        );
    }
}

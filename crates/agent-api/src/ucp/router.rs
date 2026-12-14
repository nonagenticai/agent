//! Every UCP path, in one place (port of chat-bridge `src/ucp/router.ts`): the two profile documents
//! and the REST endpoint `/ucp` (Create/Get/Update/Complete/Cancel Checkout, catalog search/lookup).
//!
//! Every API request is verified for TAP (a LABEL and a rate tier, never a gate), named by its
//! `UCP-Agent` platform profile (fetched through the SSRF guard and negotiated), checked against
//! the per-network limit, and — for the state-changing checkout operations with an
//! `Idempotency-Key` — claimed and replayed or refused 409.

use axum::body::Body;
use axum::extract::{Request, State};
use axum::http::request::Parts;
use axum::http::{HeaderMap, HeaderName, HeaderValue, Method, StatusCode, header};
use axum::response::{IntoResponse, Response};
use serde_json::{Map, Value, json};

use super::catalog;
use super::checkout::{self, Ctx, UcpResult};
use super::idempotency::{self, Claim};
use super::profile::{
    CAP_CHECKOUT, CAP_LOOKUP, CAP_SEARCH, UcpError, business_profile, load_platform_profile,
    negotiate, parse_ucp_agent, test_agent_profile,
};
use crate::site_channel::{
    RATE_WINDOW_SECONDS, cf_country, ip_hash as hash_ip, json_response, percent_decode, raw_ip,
    user_agent,
};
use crate::state::AppState;
use crate::tap::{SignedBody, VerifyOptions, earns_rate_tier, verify_agent_signature};

// ── The two profile documents ──────────────────────────────────────────────────────────────────

pub async fn handle_business_profile(State(st): State<AppState>, req: Request) -> Response {
    profile_response(req, business_profile(&st.cfg.ucp))
}

pub async fn handle_test_profile(State(st): State<AppState>, req: Request) -> Response {
    profile_response(req, test_agent_profile(&st.cfg.ucp))
}

fn profile_response(req: Request, doc: Value) -> Response {
    let method = req.method().clone();
    if method != Method::GET && method != Method::HEAD {
        return json_with_headers(
            405,
            json!({"code": "method_not_allowed", "content": "GET only"}),
            vec![("allow".to_string(), "GET".to_string())],
        );
    }
    let body = if method == Method::HEAD {
        String::new()
    } else {
        serde_json::to_string(&doc).unwrap_or_else(|_| "{}".into())
    };
    Response::builder()
        .status(StatusCode::OK)
        .header(header::CONTENT_TYPE, "application/json")
        .header(header::CACHE_CONTROL, "public, max-age=60")
        .body(Body::from(body))
        .unwrap_or_else(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response())
}

// ── The REST endpoint ──────────────────────────────────────────────────────────────────────────

pub async fn handle_api(State(st): State<AppState>, req: Request) -> Response {
    let (parts, body) = req.into_parts();
    let request_id = parts
        .headers
        .get("request-id")
        .and_then(|v| v.to_str().ok())
        .filter(|v| (1..=200).contains(&v.len()) && v.bytes().all(|b| (0x21..=0x7e).contains(&b)))
        .map(str::to_string);
    let mut response = api_inner(&st, parts, body).await;
    if let Some(rid) = request_id
        && let Ok(value) = HeaderValue::from_str(&rid)
    {
        response.headers_mut().insert("request-id", value);
    }
    response
}

#[derive(Clone, Debug)]
enum Op {
    Create,
    Get(String),
    Update(String),
    Complete(String),
    Cancel(String),
    Search,
    Lookup,
}

impl Op {
    fn is_idempotent_exempt(&self) -> bool {
        matches!(self, Op::Get(_) | Op::Search | Op::Lookup)
    }

    fn needs_body(&self) -> bool {
        matches!(self, Op::Create | Op::Update(_) | Op::Lookup)
    }

    fn needed_capability(&self) -> &'static str {
        match self {
            Op::Search => CAP_SEARCH,
            Op::Lookup => CAP_LOOKUP,
            _ => CAP_CHECKOUT,
        }
    }
}

fn method_not_allowed(allow: &str) -> Response {
    json_with_headers(
        405,
        json!({"code": "method_not_allowed", "content": format!("{allow} only")}),
        vec![("allow".to_string(), allow.to_string())],
    )
}

#[allow(clippy::result_large_err)] // the Err is a ready-to-send Response, as in connectors::runtime
fn match_op(cfg: &super::UcpConfig, method: &Method, path: &str) -> Result<Op, Response> {
    let m = method.as_str();
    if path == "/ucp/checkout-sessions" {
        return if m == "POST" {
            Ok(Op::Create)
        } else {
            Err(method_not_allowed("POST"))
        };
    }
    if path == "/ucp/catalog/search" {
        return if m == "POST" {
            Ok(Op::Search)
        } else {
            Err(method_not_allowed("POST"))
        };
    }
    if path == "/ucp/catalog/lookup" {
        return if m == "POST" {
            Ok(Op::Lookup)
        } else {
            Err(method_not_allowed("POST"))
        };
    }
    if let Some(rest) = path.strip_prefix("/ucp/checkout-sessions/") {
        if let Some((id, action)) = rest.split_once('/') {
            if !id.is_empty()
                && !action.contains('/')
                && (action == "complete" || action == "cancel")
            {
                if m != "POST" {
                    return Err(method_not_allowed("POST"));
                }
                let id = percent_decode(id).unwrap_or_else(|| id.to_string());
                return Ok(if action == "complete" {
                    Op::Complete(id)
                } else {
                    Op::Cancel(id)
                });
            }
        } else if !rest.is_empty() {
            let id = percent_decode(rest).unwrap_or_else(|| rest.to_string());
            return match m {
                "GET" => Ok(Op::Get(id)),
                "PUT" => Ok(Op::Update(id)),
                _ => Err(method_not_allowed("GET, PUT")),
            };
        }
    }
    Err(json_response(
        StatusCode::NOT_FOUND,
        checkout::error_response(
            cfg,
            "not_found",
            "Unknown UCP path.",
            "unrecoverable",
            false,
        ),
    ))
}

#[allow(clippy::result_large_err)] // the Err is a ready-to-send Response, as in connectors::runtime
async fn read_body(
    st: &AppState,
    method: &Method,
    headers: &HeaderMap,
    body: Body,
) -> Result<Option<Vec<u8>>, Response> {
    let max = st.cfg.ucp.max_body_bytes;
    if method == Method::GET || method == Method::HEAD {
        return Ok(None);
    }
    if headers
        .get(header::CONTENT_LENGTH)
        .and_then(|v| v.to_str().ok())
        .and_then(|s| s.trim().parse::<usize>().ok())
        .is_some_and(|n| n > max)
    {
        return Err(too_large(max));
    }
    match axum::body::to_bytes(body, max).await {
        Ok(bytes) if bytes.len() > max => Err(too_large(max)),
        Ok(bytes) if bytes.is_empty() => Ok(None),
        Ok(bytes) => Ok(Some(bytes.to_vec())),
        Err(_) => Err(too_large(max)),
    }
}

fn too_large(max: usize) -> Response {
    json_response(
        StatusCode::PAYLOAD_TOO_LARGE,
        json!({"code": "payload_too_large", "content": format!("request body over {max} bytes")}),
    )
}

fn json_text_response(status: u16, text: String, headers: Vec<(String, String)>) -> Response {
    let status = StatusCode::from_u16(status).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR);
    let mut builder = Response::builder()
        .status(status)
        .header(header::CONTENT_TYPE, "application/json")
        .header(header::CACHE_CONTROL, "no-store")
        .header(header::PRAGMA, "no-cache");
    for (name, value) in headers {
        if let (Ok(n), Ok(v)) = (
            HeaderName::from_bytes(name.as_bytes()),
            HeaderValue::from_str(&value),
        ) {
            builder = builder.header(n, v);
        }
    }
    builder
        .body(Body::from(text))
        .unwrap_or_else(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response())
}

fn json_with_headers(status: u16, body: Value, headers: Vec<(String, String)>) -> Response {
    let text = serde_json::to_string(&body).unwrap_or_else(|_| "{}".into());
    json_text_response(status, text, headers)
}

fn result_response(result: UcpResult) -> Response {
    let text = serde_json::to_string(&result.body).unwrap_or_else(|_| "{}".into());
    json_text_response(result.status, text, result.headers)
}

fn transport_error(st: &AppState, e: &UcpError, ip: &str) -> Response {
    let headers = if e.status == 429 {
        vec![(
            "retry-after".to_string(),
            st.ucp.limiter.retry_after("ucp-profile", ip).to_string(),
        )]
    } else {
        Vec::new()
    };
    json_with_headers(
        e.status,
        json!({
            "code": e.code,
            "content": e.content,
            "continue_url": format!("{}/book/request", st.cfg.ucp.site_public_url),
        }),
        headers,
    )
}

async fn api_inner(st: &AppState, parts: Parts, body: Body) -> Response {
    let method = parts.method.clone();
    let path = parts.uri.path().to_string();
    let headers = parts.headers.clone();
    let bytes = match read_body(st, &method, &headers, body).await {
        Ok(b) => b,
        Err(resp) => return resp,
    };
    let ip = hash_ip(&headers);
    let raw_ip_value = raw_ip(&headers);
    let ua = user_agent(&headers);
    let country = cf_country(&headers);
    let signed_body = match &bytes {
        Some(b) => SignedBody::Bytes(b.as_slice()),
        None => SignedBody::None,
    };
    let tap = verify_agent_signature(
        st,
        &method,
        &parts.uri,
        &headers,
        signed_body,
        VerifyOptions {
            cache_only: false,
            public_url: None,
            ip_hash: Some(ip.clone()),
        },
    )
    .await;
    // An unsigned UCP request also drives the shared once-a-minute retention sweep.
    crate::site_channel::maybe_purge(&st.db, &st.purge);
    let cfg = &st.cfg.ucp;
    let mut limit = cfg.requests_per_ip;
    if earns_rate_tier(st, &tap) {
        limit = (limit as f64 * st.cfg.tap.rate_multiplier.max(1) as f64).floor() as i64;
    }
    if !st
        .ucp
        .limiter
        .allow("ucp-req", &ip, limit, RATE_WINDOW_SECONDS)
    {
        let s = st.ucp.limiter.retry_after("ucp-req", &ip);
        return json_with_headers(
            429,
            json!({
                "code": "rate_limited",
                "content": format!("too many UCP requests from this network; retry in {s}s"),
            }),
            vec![("retry-after".to_string(), s.to_string())],
        );
    }
    let op = match match_op(cfg, &method, &path) {
        Ok(op) => op,
        Err(resp) => return resp,
    };

    // Negotiation: every request names its platform profile, which is fetched (cached) and
    // intersected with ours.
    let ucp_agent = crate::tap::sig::header_field(&headers, "ucp-agent");
    let agent = match parse_ucp_agent(ucp_agent.as_deref(), cfg) {
        Ok(a) => a,
        Err(e) => return transport_error(st, &e, &ip),
    };
    let platform_profile = match load_platform_profile(st, &agent.0, &ip).await {
        Ok(p) => p,
        Err(e) => return transport_error(st, &e, &ip),
    };
    let capabilities = match negotiate(cfg, &platform_profile, agent.1.as_deref()) {
        Ok(c) => c,
        Err(e) => return transport_error(st, &e, &ip),
    };
    let ctx = Ctx {
        ip_hash: ip.clone(),
        raw_ip: raw_ip_value,
        user_agent: ua,
        cf_country: country,
        headers: headers.clone(),
        profile: platform_profile,
        capabilities,
        tap,
    };
    let needed = op.needed_capability();
    if !ctx.capabilities.contains_key(needed) {
        return json_with_headers(
            200,
            json!({
                "ucp": {"version": cfg.version, "status": "error", "capabilities": {}},
                "messages": [{
                    "type": "error",
                    "code": "capabilities_incompatible",
                    "severity": "unrecoverable",
                    "content": format!(
                        "No compatible capabilities in the intersection: this operation needs {needed} at {}, and the platform profile does not declare it.",
                        cfg.version
                    ),
                }],
                "continue_url": format!("{}/book/request", cfg.site_public_url),
            }),
            Vec::new(),
        );
    }

    let body_map: Map<String, Value> = match &bytes {
        Some(bytes) => match serde_json::from_slice::<Value>(bytes) {
            Ok(Value::Object(map)) => map,
            _ => {
                return json_response(
                    StatusCode::BAD_REQUEST,
                    json!({"code": "invalid_request", "content": "the request body is not a JSON object"}),
                );
            }
        },
        None if op.needs_body() => {
            return json_response(
                StatusCode::BAD_REQUEST,
                json!({"code": "invalid_request", "content": "a JSON request body is required"}),
            );
        }
        None => Map::new(),
    };

    let key_header = crate::tap::sig::header_field(&headers, "idempotency-key");
    if key_header.is_none() || op.is_idempotent_exempt() {
        return match run_op(st, &ctx, &body_map, &op).await {
            Ok(r) => result_response(r),
            Err(e) => internal_error(e),
        };
    }
    let key = key_header.unwrap_or_default();
    if !idempotency::valid_key(&key) {
        return json_response(
            StatusCode::BAD_REQUEST,
            json!({"code": "invalid_request", "content": "Idempotency-Key must be 1-255 printable characters"}),
        );
    }
    let scope = format!("{ip} {}", ctx.profile.url);
    let fp = idempotency::fingerprint(method.as_str(), &path, bytes.as_deref());
    match idempotency::claim(&st.db, &scope, &key, &fp, cfg.idempotency_ttl_seconds).await {
        Err(e) => internal_error(e.into()),
        Ok(Claim::Replay { status, body }) => {
            let code = u16::try_from(status).unwrap_or(404);
            json_text_response(
                code,
                body,
                vec![("idempotent-replayed".to_string(), "true".to_string())],
            )
        }
        Ok(Claim::Conflict { reason }) => {
            let (code, content) = if reason == "mismatch" {
                (
                    "idempotency_key_reused",
                    "This Idempotency-Key was used with a different request.",
                )
            } else {
                (
                    "idempotency_in_progress",
                    "A request with this Idempotency-Key is still being processed; retry shortly.",
                )
            };
            json_response(
                StatusCode::CONFLICT,
                json!({"code": code, "content": content}),
            )
        }
        Ok(Claim::Run) => {
            let result = match run_op(st, &ctx, &body_map, &op).await {
                Ok(r) => r,
                Err(e) => {
                    let _ = idempotency::finish(&st.db, &scope, &key, 500, "").await;
                    return internal_error(e);
                }
            };
            let text = serde_json::to_string(&result.body).unwrap_or_else(|_| "{}".into());
            if result.retryable || result.status == 429 {
                let _ = idempotency::release(&st.db, &scope, &key).await;
            } else {
                let _ =
                    idempotency::finish(&st.db, &scope, &key, result.status as i32, &text).await;
            }
            json_text_response(result.status, text, result.headers)
        }
    }
}

fn internal_error(e: anyhow::Error) -> Response {
    tracing::error!(error = %format!("{e:#}"), "ucp_internal_error");
    json_response(
        StatusCode::INTERNAL_SERVER_ERROR,
        json!({"error": {"code": "internal"}}),
    )
}

async fn run_op(
    st: &AppState,
    ctx: &Ctx,
    body: &Map<String, Value>,
    op: &Op,
) -> Result<UcpResult, anyhow::Error> {
    match op {
        Op::Create => checkout::create_checkout(st, ctx, body).await,
        Op::Get(id) => checkout::get_checkout(st, ctx, id).await,
        Op::Update(id) => checkout::update_checkout(st, ctx, id, body).await,
        Op::Complete(id) => checkout::complete_checkout(st, ctx, id, body).await,
        Op::Cancel(id) => checkout::cancel_checkout(st, ctx, id).await,
        Op::Lookup => Ok(catalog_lookup(st, ctx, body)),
        Op::Search => Ok(catalog_search(st, ctx, body)),
    }
}

fn catalog_meta(ctx: &Ctx, cfg: &super::UcpConfig, cap: &str) -> Value {
    let mut capabilities = Map::new();
    capabilities.insert(
        cap.to_string(),
        ctx.capabilities
            .get(cap)
            .cloned()
            .unwrap_or_else(|| json!([])),
    );
    json!({
        "version": cfg.version,
        "status": "success",
        "capabilities": Value::Object(capabilities),
    })
}

fn catalog_lookup(st: &AppState, ctx: &Ctx, body: &Map<String, Value>) -> UcpResult {
    let Some(array) = body.get("ids").and_then(Value::as_array) else {
        return UcpResult::new(
            400,
            json!({"code": "invalid_request", "content": "ids must be 1-50 strings"}),
        );
    };
    let valid = (1..=50).contains(&array.len())
        && array
            .iter()
            .all(|i| i.as_str().is_some_and(|s| s.chars().count() <= 200));
    if !valid {
        return UcpResult::new(
            400,
            json!({"code": "invalid_request", "content": "ids must be 1-50 strings"}),
        );
    }
    let ids: Vec<String> = array
        .iter()
        .filter_map(|v| v.as_str().map(str::to_string))
        .collect();
    let (products, missing) = catalog::lookup(
        &st.cfg.ucp.site_public_url,
        &ids,
        &st.cfg.ucp.available_langs,
    );
    let messages: Vec<Value> = missing
        .iter()
        .map(|id| {
            json!({
                "type": "info",
                "code": "not_found",
                "content": format!(
                    "No product or variant with id {}.",
                    id.chars().take(80).collect::<String>()
                ),
            })
        })
        .collect();
    UcpResult::new(
        200,
        json!({
            "ucp": catalog_meta(ctx, &st.cfg.ucp, CAP_LOOKUP),
            "products": products,
            "messages": messages,
        }),
    )
}

fn catalog_search(st: &AppState, ctx: &Ctx, body: &Map<String, Value>) -> UcpResult {
    let products = catalog::search(
        &st.cfg.ucp.site_public_url,
        body.get("query"),
        &st.cfg.ucp.available_langs,
    );
    UcpResult::new(
        200,
        json!({
            "ucp": catalog_meta(ctx, &st.cfg.ucp, CAP_SEARCH),
            "products": products,
            "messages": [],
        }),
    )
}

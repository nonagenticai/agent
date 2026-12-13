//! Poppy 1.0 error responses (spec §8.13, §9). Two shapes, chosen by WHERE the error happens,
//! never by what it is:
//!
//! - token / revocation endpoint: an OAuth error body, HTTP 400/401/429;
//! - resource requests (conversations, tasks, feedback): a JSON body `{error}`, including
//!   `invalid_session` and `version_unsupported`.
//!
//! Every Poppy response is `Cache-Control: no-store`: the document and the refusals must reflect
//! the deployment's state the moment it changes. Descriptions are ours, never an echo of attacker
//! input or of anything about another user.
use axum::Json;
use axum::http::{HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Response};
use serde_json::{Value, json};

#[derive(Debug, Clone)]
pub struct PoppyError {
    pub code: &'static str,
    pub status: StatusCode,
    pub description: Option<String>,
    /// `Retry-After`, in seconds; set only for `rate_limited`.
    pub retry_after: Option<u64>,
    /// Extra top-level members merged into the JSON body after `error` and `error_description`
    /// (e.g. `direct_conversation_open`'s `conversation_id`, §8.10). Values are ours, never an
    /// echo of attacker input; a conversation id names a conversation the caller already owns.
    pub extra: Vec<(&'static str, Value)>,
}

pub type PoppyResult<T> = Result<T, PoppyError>;

impl PoppyError {
    pub fn new(code: &'static str, status: StatusCode, description: impl Into<String>) -> Self {
        Self {
            code,
            status,
            description: Some(description.into()),
            retry_after: None,
            extra: Vec::new(),
        }
    }

    /// Add a top-level member to the error body (`{error, …extra}`), keeping the builder chainable.
    pub fn with_extra(mut self, key: &'static str, value: Value) -> Self {
        self.extra.push((key, value));
        self
    }

    /// 400 `invalid_request`: the request itself is malformed (a form problem, not a credential).
    pub fn invalid_request(description: impl Into<String>) -> Self {
        Self::new("invalid_request", StatusCode::BAD_REQUEST, description)
    }

    /// 401 `invalid_client` (RFC 7523 §3.2): the client assertion was refused.
    pub fn invalid_client(description: impl Into<String>) -> Self {
        Self::new("invalid_client", StatusCode::UNAUTHORIZED, description)
    }

    /// 400 `invalid_session` (§5.3): the Session or its delegation was refused.
    pub fn invalid_session(description: impl Into<String>) -> Self {
        Self::new("invalid_session", StatusCode::BAD_REQUEST, description)
    }

    /// 500: our failure, never the caller's. The description names nothing the caller sent.
    pub fn internal() -> Self {
        Self {
            code: "internal_error",
            status: StatusCode::INTERNAL_SERVER_ERROR,
            description: None,
            retry_after: None,
            extra: Vec::new(),
        }
    }

    /// 429 `rate_limited`, with the seconds until the window reopens.
    pub fn rate_limited(retry_after_s: u64) -> Self {
        Self {
            code: "rate_limited",
            status: StatusCode::TOO_MANY_REQUESTS,
            description: None,
            retry_after: Some(retry_after_s.max(1)),
            extra: Vec::new(),
        }
    }
}

impl IntoResponse for PoppyError {
    fn into_response(self) -> Response {
        let mut body = json!({ "error": self.code });
        if let Some(d) = self.description {
            body["error_description"] = Value::String(d);
        }
        if !self.extra.is_empty()
            && let Some(map) = body.as_object_mut()
        {
            for (k, v) in self.extra {
                map.insert(k.to_string(), v);
            }
        }
        let mut resp = (self.status, Json(body)).into_response();
        let h = resp.headers_mut();
        h.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
        h.insert(header::PRAGMA, HeaderValue::from_static("no-cache"));
        if let Some(s) = self.retry_after {
            h.insert(
                header::RETRY_AFTER,
                HeaderValue::from_str(&s.to_string()).unwrap_or(HeaderValue::from_static("1")),
            );
        }
        resp
    }
}

/// The credentials-free 200 the revocation endpoint answers (RFC 7009). Nothing was issued, so
/// nothing is stored; the body is `null` exactly as the RFC 7009 responder has always answered.
pub fn revoked() -> Response {
    let mut resp = (StatusCode::OK, Json(Value::Null)).into_response();
    let h = resp.headers_mut();
    h.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    h.insert(header::PRAGMA, HeaderValue::from_static("no-cache"));
    resp
}

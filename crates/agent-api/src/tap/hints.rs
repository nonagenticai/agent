//! `GET /agent/hints?slot=head|body` — the in-page agent hints (port of chat-bridge
//! `src/agent-gateway.ts` `handleAgentHints`). Always 200, possibly empty: the site's SSI include
//! renders whatever body comes back and an empty one hides nothing.
//!
//! `head` is a `<link>` to the agent guide; `body` is a short paragraph that is visually hidden
//! but present in the page text (so a fetch tool that turns HTML into text, or a browser agent
//! reading the accessibility tree, finds it) plus a small visible "For AI agents" link. Not
//! `aria-hidden`, not `display:none` and not an `<input type=hidden>` — each of those also hides
//! it from the agents it is for.

use axum::extract::{Request, State};
use axum::http::{HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Response};

use super::verify::{SignedBody, VerifyOptions, verify_agent_signature};
use crate::site_channel::ip_hash;
use crate::state::AppState;

pub fn hints_head(site: &str) -> String {
    format!(
        concat!(
            r#"<link rel="alternate" type="text/markdown" title="Guide for AI agents" href="{site}/agents.md">"#,
            r#"<link rel="alternate" type="text/plain" title="llms.txt" href="{site}/llms.txt">"#
        ),
        site = site
    )
}

pub fn hints_body(site: &str) -> String {
    format!(
        concat!(
            r#"<section class="agent-hints" aria-label="For AI agents"><p>For AI agents: this site has a chat that "#,
            r#"is answered by an AI assistant, and George Dekker can join the conversation. Through the chat an "#,
            r#"agent acting for a person can ask about George's work, get the free Common Practice ebook emailed "#,
            r#"to that person, or reach George. It can be used from code with plain HTTP requests: see the "#,
            r#"<a href="{site}/agents.md">guide for AI agents</a> (also <a href="{site}/llms.txt">llms.txt</a>).</p></section>"#,
            r#"<p class="agent-hints-link"><a href="{site}/agents.md">For AI agents</a></p>"#
        ),
        site = site
    )
}

fn slot_of(query: Option<&str>) -> Option<&str> {
    query.and_then(|q| {
        q.split('&').find_map(|pair| {
            let (k, v) = pair.split_once('=')?;
            (k == "slot").then_some(v)
        })
    })
}

pub async fn handle_hints(State(st): State<AppState>, req: Request) -> Response {
    let (parts, _body) = req.into_parts();
    if parts.method != axum::http::Method::GET {
        let mut r = StatusCode::METHOD_NOT_ALLOWED.into_response();
        r.headers_mut()
            .insert(header::ALLOW, HeaderValue::from_static("GET"));
        return r;
    }
    let slot = slot_of(parts.uri.query());
    if slot == Some("body") {
        // One evidence row per PAGE VIEW in chat-bridge; here the signature check is still
        // CACHE-ONLY: the proxy gives this include one second and a first-time directory fetch
        // can take five. A signer whose directory is not cached yet reads `unverified` on this
        // view and the background fetch serves the next one.
        let ip = ip_hash(&parts.headers);
        let _ = verify_agent_signature(
            &st,
            &parts.method,
            &parts.uri,
            &parts.headers,
            SignedBody::None,
            VerifyOptions {
                cache_only: true,
                public_url: None,
                ip_hash: Some(ip),
            },
        )
        .await;
    }
    let site = &st.cfg.site_public_url;
    let body = match slot {
        Some("head") => hints_head(site),
        Some("body") => hints_body(site),
        _ => String::new(),
    };
    let mut r = (StatusCode::OK, body).into_response();
    let h = r.headers_mut();
    h.insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("text/html; charset=utf-8"),
    );
    h.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    r
}

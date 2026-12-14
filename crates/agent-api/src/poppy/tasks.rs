//! Poppy 1.0 tasks and feedback (spec §9; port of chat-bridge `src/poppy/tasks.ts`).
//!
//! This company lists no excluded tasks and publishes no skills, so `GET /poppy/tasks` answers only
//! where to report a task that cannot be done. A report is somebody else's text: it is bounded,
//! stored as tenant data (`poppy_feedback`), and never reaches a model.
use std::net::SocketAddr;

use axum::body::Bytes;
use axum::extract::{ConnectInfo, Extension, State};
use axum::http::{HeaderMap, StatusCode, Uri};
use axum::response::{IntoResponse, Response};
use serde_json::json;

use super::conversations::{caller_for, limited, network, no_store, read_body};
use super::error::{PoppyError, PoppyResult};
use crate::state::AppState;

/// `GET /poppy/tasks` (§9.1): the feedback endpoint and nothing else. Session-authenticated.
pub async fn tasks(
    State(st): State<AppState>,
    peer: Option<Extension<ConnectInfo<SocketAddr>>>,
    headers: HeaderMap,
    uri: Uri,
) -> Response {
    let peer = peer.map(|Extension(ConnectInfo(a))| a);
    match caller_for(&st, &headers, peer, "GET", uri.path()).await {
        Ok(_) => no_store(
            StatusCode::OK,
            json!({
                "feedback": {"endpoint": format!("{}/poppy/feedback", st.cfg.poppy.public_base_url)},
            }),
        ),
        Err(e) => e.into_response(),
    }
}

/// `POST /poppy/feedback` (§9.3): a bounded report, one post per network window, 202 with no body.
pub async fn feedback(
    State(st): State<AppState>,
    peer: Option<Extension<ConnectInfo<SocketAddr>>>,
    headers: HeaderMap,
    uri: Uri,
    body: Bytes,
) -> Response {
    match feedback_inner(
        &st,
        &headers,
        peer.map(|Extension(ConnectInfo(a))| a),
        &uri,
        &body,
    )
    .await
    {
        // §9.3: 202 with no body (a `null` JSON body is still a body).
        Ok(()) => {
            let mut resp = StatusCode::ACCEPTED.into_response();
            resp.headers_mut().insert(
                axum::http::header::CACHE_CONTROL,
                axum::http::HeaderValue::from_static("no-store"),
            );
            resp
        }
        Err(e) => e.into_response(),
    }
}

async fn feedback_inner(
    st: &AppState,
    headers: &HeaderMap,
    peer: Option<SocketAddr>,
    uri: &Uri,
    body: &Bytes,
) -> PoppyResult<()> {
    let caller = caller_for(st, headers, peer, "POST", uri.path()).await?;
    let body = read_body(body)?;
    let text = |key: &str, max: usize| -> PoppyResult<String> {
        body.get(key)
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|v| !v.is_empty())
            .map(str::to_string)
            .ok_or_else(|| {
                PoppyError::invalid_request(format!(
                    "{key} is required, a string of at most {max} characters"
                ))
            })
            .and_then(|v| {
                if v.len() > max {
                    Err(PoppyError::invalid_request(format!(
                        "{key} is longer than {max} characters"
                    )))
                } else {
                    Ok(v)
                }
            })
    };
    let task = text("task", 200)?;
    let description = text("description", 2_000)?;
    let ip_hash = network(headers, peer);
    limited(
        st,
        &format!("poppy-ip-feedback:{ip_hash}"),
        st.cfg.poppy.feedback_per_ip,
    )
    .await?;
    let mut tx = crate::conversations::store::begin_job(&st.db, caller.tenant, caller.job)
        .await
        .map_err(|_| PoppyError::internal())?;
    sqlx::query(
        "INSERT INTO poppy_feedback (client_id, user_id, sid, task, description) \
         VALUES ($1, $2, $3, $4, $5)",
    )
    .bind(&caller.client_id)
    .bind(&caller.user_id)
    .bind(&caller.sid)
    .bind(&task)
    .bind(&description)
    .execute(&mut *tx)
    .await
    .map_err(|_| PoppyError::internal())?;
    tx.commit().await.map_err(|_| PoppyError::internal())?;
    tracing::info!(
        client = %caller.client_id,
        sid = %caller.sid,
        task = %task,
        "poppy feedback filed"
    );
    Ok(())
}

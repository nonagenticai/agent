//! Slice S1 — session, message, question routes (owned by slice S1).
//!
//! - `GET  /api/authoring/sessions` — any member: `{"sessions": [AuthoringSession, …]}`.
//! - `POST /api/authoring/sessions` — tenant_admin: 201 `AuthoringSession`.
//! - `GET  /api/authoring/sessions/{id}` — any member: `SessionView` (lazy ingest refresh first, best effort).
//! - `POST /api/authoring/sessions/{id}/messages` — tenant_admin: `{"turn": AuthoringTurn, "session": SessionView}`
//!   as JSON, or as one SSE `turn` event when `stream: true`.
//! - `GET  /api/authoring/sessions/{id}/questions` — any member: `{"questions": [AuthoringQuestion, …]}`.
//! - `POST /api/authoring/sessions/{id}/questions/{q}/answer` — tenant_admin: `{"question": AuthoringQuestion}`.
use std::convert::Infallible;

use axum::extract::State;
use axum::http::StatusCode;
use axum::response::sse::{Event, Sse};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use futures_util::stream;
use serde_json::{Value, json};
use uuid::Uuid;

use crate::authoring::{engine, session, store, types};
use crate::error::{ApiError, ApiJson, ApiPath, ApiResult};
use crate::state::AppState;
use crate::tenancy::{Member, Requires, role};

pub fn routes() -> Router<AppState> {
    Router::new()
        .route(
            "/api/authoring/sessions",
            get(list_sessions).post(create_session),
        )
        .route("/api/authoring/sessions/{id}", get(get_session))
        .route("/api/authoring/sessions/{id}/messages", post(send_message))
        .route(
            "/api/authoring/sessions/{id}/questions",
            get(list_questions),
        )
        .route(
            "/api/authoring/sessions/{id}/questions/{q}/answer",
            post(answer_question),
        )
}

async fn list_sessions(Member(t): Member, State(st): State<AppState>) -> ApiResult<Json<Value>> {
    let mut tx = t.begin(&st.db).await?;
    let sessions = store::list_sessions(&mut tx).await?;
    tx.commit().await?;
    Ok(Json(json!({ "sessions": sessions })))
}

async fn create_session(
    Requires(t, _): Requires<role::TenantAdmin>,
    State(st): State<AppState>,
    ApiJson(body): ApiJson<types::CreateSession>,
) -> ApiResult<(StatusCode, Json<types::AuthoringSession>)> {
    let mut tx = t.begin(&st.db).await?;
    let row = session::create(&mut tx, &t.caller.sub, body).await?;
    tx.commit().await?;
    Ok((StatusCode::CREATED, Json(row)))
}

async fn get_session(
    Member(t): Member,
    State(st): State<AppState>,
    ApiPath(id): ApiPath<Uuid>,
) -> ApiResult<Json<types::SessionView>> {
    // Best effort lazy refresh of ingest state (S2). A refresh failure falls back to the stored rows.
    let _ = crate::authoring::ingest::refresh_session_artifacts(&st.db, &st, t.tenant, id).await;
    let mut tx = t.begin(&st.db).await?;
    let view = session::view(&mut tx, id).await?;
    tx.commit().await?;
    Ok(Json(view))
}

async fn send_message(
    Requires(t, _): Requires<role::TenantAdmin>,
    State(st): State<AppState>,
    ApiPath(id): ApiPath<Uuid>,
    ApiJson(body): ApiJson<types::SendMessage>,
) -> ApiResult<Response> {
    let text = session::validate_message(&body.text, !body.attachments.is_empty())?;
    let mut tx = t.begin(&st.db).await?;
    store::get_session(&mut tx, id).await?;
    for attachment in &body.attachments {
        match store::get_artifact(&mut tx, id, *attachment).await {
            Ok(_) => {}
            // Only a missing artifact is the client's invalid attachment; a database failure
            // propagates as itself.
            Err(ApiError::Missing(_, _)) => {
                return Err(ApiError::Unprocessable(
                    "invalid_attachment",
                    "An attachment does not belong to this session.".into(),
                ));
            }
            Err(e) => return Err(e),
        }
    }
    // One running turn per session: a second concurrent POST is refused (409 `turn_in_progress`)
    // instead of running a parallel engine loop over the same history. `begin_turn` hands back
    // the lease token used to release (or refresh) this exact claim.
    let Some(turn_token) = store::begin_turn(&mut tx, id).await? else {
        return Err(ApiError::Conflict(
            "turn_in_progress",
            "Another turn is already running for this session.".into(),
        ));
    };
    let admin_turn = session::persist_admin_turn(&mut tx, id, &text, &body.attachments).await?;
    store::touch_session(&mut tx, id).await?;
    tx.commit().await?;

    // Lazy artifact refresh before the turn (best effort; strata unreachable keeps stored rows).
    let _ = crate::authoring::ingest::refresh_session_artifacts(&st.db, &st, t.tenant, id).await;
    let run = engine::run_turn(&st.db, &st, &t, id, turn_token, admin_turn.id, &text).await;
    // Release the turn slot whatever the engine returned (the model loop never holds a transaction).
    // Only this turn's own token clears the claim (a stale release never clears a newer token).
    if let Ok(mut ctx) = t.begin(&st.db).await {
        let _ = store::clear_turn(&mut ctx, id, turn_token).await;
        let _ = ctx.commit().await;
    }
    let assistant = run?;

    let mut tx = t.begin(&st.db).await?;
    let view = session::view(&mut tx, id).await?;
    tx.commit().await?;
    let payload = json!({"turn": assistant, "session": view});

    if body.stream {
        let event = Event::default().event("turn").data(payload.to_string());
        let stream = stream::once(async move { Ok::<_, Infallible>(event) });
        Ok(Sse::new(stream).into_response())
    } else {
        Ok(Json(payload).into_response())
    }
}

async fn list_questions(
    Member(t): Member,
    State(st): State<AppState>,
    ApiPath(id): ApiPath<Uuid>,
) -> ApiResult<Json<Value>> {
    let mut tx = t.begin(&st.db).await?;
    store::get_session(&mut tx, id).await?;
    let questions = store::list_questions(&mut tx, id).await?;
    tx.commit().await?;
    Ok(Json(json!({ "questions": questions })))
}

async fn answer_question(
    Requires(t, _): Requires<role::TenantAdmin>,
    State(st): State<AppState>,
    ApiPath((id, qid)): ApiPath<(Uuid, Uuid)>,
    ApiJson(body): ApiJson<types::AnswerQuestion>,
) -> ApiResult<Json<Value>> {
    let (waive, answer) = session::validate_answer(body)?;
    let mut tx = t.begin(&st.db).await?;
    store::get_session(&mut tx, id).await?;
    let question =
        store::resolve_question(&mut tx, id, qid, waive, answer.as_deref(), &t.caller.sub).await?;
    store::touch_session(&mut tx, id).await?;
    tx.commit().await?;
    Ok(Json(json!({ "question": question })))
}

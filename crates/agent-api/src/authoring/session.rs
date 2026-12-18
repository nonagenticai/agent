//! Slice S1 — authoring session service: session CRUD, turn persistence, questions, completeness
//! (`complete` is false while a blocking question is `asked`), session view assembly.
use serde_json::json;
use sqlx::PgConnection;
use uuid::Uuid;

use super::store;
use super::types::*;
use crate::error::{ApiError, ApiResult};

/// Longest session title (0287 CHECK `char_length(title) <= 200`).
pub const MAX_TITLE: usize = 200;
/// Longest admin/assistant turn text (0287 CHECK `char_length(text) <= 20000`).
pub const MAX_MESSAGE: usize = 20000;
/// Longest question answer (0287 CHECK `char_length(answer) <= 4000`).
pub const MAX_ANSWER: usize = 4000;
/// Longest question field (0287 CHECK `char_length(field) <= 200`).
pub const MAX_FIELD: usize = 200;
/// Longest question prompt (0287 CHECK `char_length(prompt) <= 2000`).
pub const MAX_PROMPT: usize = 2000;

/// Truncate `s` to at most `max` characters (never splits a UTF-8 scalar).
pub fn truncate_chars(s: &str, max: usize) -> String {
    if s.chars().count() <= max {
        s.to_string()
    } else {
        s.chars().take(max).collect()
    }
}

/// A validated session-create body.
pub struct NewSession {
    pub title: String,
    pub scope: String,
}

/// Validate `POST /api/authoring/sessions`: scope in [`SCOPES`] (default `create`), trimmed title of at
/// most [`MAX_TITLE`] characters (default `""`).
pub fn validate_create(body: CreateSession) -> ApiResult<NewSession> {
    let scope = body
        .scope
        .unwrap_or_else(|| "create".to_string())
        .trim()
        .to_string();
    if !SCOPES.contains(&scope.as_str()) {
        return Err(ApiError::Unprocessable(
            "invalid_scope",
            format!("scope must be one of: {}.", SCOPES.join(", ")),
        ));
    }
    let title = body.title.unwrap_or_default().trim().to_string();
    if title.contains('\0') {
        return Err(ApiError::Unprocessable(
            "invalid_title",
            "A session title may not contain NUL.".into(),
        ));
    }
    if title.chars().count() > MAX_TITLE {
        return Err(ApiError::Unprocessable(
            "invalid_title",
            format!("A session title takes at most {MAX_TITLE} characters."),
        ));
    }
    Ok(NewSession { title, scope })
}

/// Validate an admin chat message: trimmed, at most [`MAX_MESSAGE`] characters. A message with
/// attachments may omit its text (the files are the message); a message without attachments needs
/// non-blank text (`422 empty_message`).
pub fn validate_message(text: &str, has_attachments: bool) -> ApiResult<String> {
    let text = text.trim();
    if text.is_empty() {
        if !has_attachments {
            return Err(ApiError::Unprocessable(
                "empty_message",
                "Message text is required.".into(),
            ));
        }
        return Ok(String::new());
    }
    if text.contains('\0') {
        return Err(ApiError::Unprocessable(
            "invalid_message",
            "A message may not contain NUL.".into(),
        ));
    }
    if text.chars().count() > MAX_MESSAGE {
        return Err(ApiError::Unprocessable(
            "message_too_long",
            format!("A message takes at most {MAX_MESSAGE} characters."),
        ));
    }
    Ok(text.to_string())
}

/// Validate `POST .../questions/{q}/answer`: `{waive: true}`, or a non-blank answer of at most
/// [`MAX_ANSWER`] characters (422 `answer_required` when neither is given).
pub fn validate_answer(body: AnswerQuestion) -> ApiResult<(bool, Option<String>)> {
    if body.waive {
        return Ok((true, None));
    }
    let answer = body.answer.unwrap_or_default().trim().to_string();
    if answer.is_empty() {
        return Err(ApiError::Unprocessable(
            "answer_required",
            "An answer is required, or waive the question.".into(),
        ));
    }
    if answer.contains('\0') {
        return Err(ApiError::Unprocessable(
            "invalid_answer",
            "An answer may not contain NUL.".into(),
        ));
    }
    if answer.chars().count() > MAX_ANSWER {
        return Err(ApiError::Unprocessable(
            "answer_too_long",
            format!("An answer takes at most {MAX_ANSWER} characters."),
        ));
    }
    Ok((false, Some(answer)))
}

/// Create a session for `created_by` on `c`.
pub async fn create(
    c: &mut PgConnection,
    created_by: &str,
    body: CreateSession,
) -> ApiResult<AuthoringSession> {
    let new = validate_create(body)?;
    store::insert_session(c, created_by, &new.title, &new.scope).await
}

/// Persist the admin's chat turn (`ord` = the next free ord, role `admin`, no tool calls).
pub async fn persist_admin_turn(
    c: &mut PgConnection,
    session_id: Uuid,
    text: &str,
    attachments: &[Uuid],
) -> ApiResult<AuthoringTurn> {
    store::lock_session_for_turn(&mut *c, session_id).await?;
    let ord = store::next_turn_ord(&mut *c, session_id).await?;
    let no_calls = json!([]);
    let no_candidates = json!([]);
    store::insert_turn(
        c,
        session_id,
        ord,
        "admin",
        text,
        attachments,
        &no_calls,
        &no_candidates,
        0,
        0,
        None,
        None,
        None,
    )
    .await
}

/// Assemble the full [`SessionView`]. `complete` is true exactly when at least one proposal exists
/// and no blocking question is `asked`; `open_question_ids` are the open blocking question ids and
/// `waived_question_ids` the waived ones.
pub async fn view(c: &mut PgConnection, session_id: Uuid) -> ApiResult<SessionView> {
    let session = store::get_session(&mut *c, session_id).await?;
    let turns = store::list_turns(&mut *c, session_id).await?;
    let questions = store::list_questions(&mut *c, session_id).await?;
    let artifacts = store::list_artifacts(&mut *c, session_id).await?;
    let proposals = store::list_proposals(&mut *c, session_id).await?;
    let open_question_ids = store::open_blocking_question_ids(&mut *c, session_id).await?;
    let waived_question_ids = store::waived_question_ids(&mut *c, session_id).await?;
    let complete = !proposals.is_empty() && open_question_ids.is_empty();
    Ok(SessionView {
        session,
        turns,
        questions,
        artifacts,
        proposals,
        complete,
        open_question_ids,
        waived_question_ids,
    })
}

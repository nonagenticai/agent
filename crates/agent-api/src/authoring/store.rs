//! SQL helpers for the six `authoring_*` tables (0287). Every function runs on a connection that
//! is already tenant-scoped (`TenantCtx::begin` → `app.current_tenant`; RLS enforces the tenant).
use serde_json::Value;
use sqlx::PgConnection;
use uuid::Uuid;

use super::types::*;
use crate::error::{ApiError, ApiResult};

pub fn session_not_found() -> ApiError {
    ApiError::Missing(
        "authoring_session_not_found",
        "That authoring session does not exist.".into(),
    )
}

pub fn proposal_not_found() -> ApiError {
    ApiError::Missing(
        "authoring_proposal_not_found",
        "That authoring proposal does not exist.".into(),
    )
}

pub fn question_not_found() -> ApiError {
    ApiError::Missing(
        "authoring_question_not_found",
        "That authoring question does not exist.".into(),
    )
}

pub fn artifact_not_found() -> ApiError {
    ApiError::Missing(
        "authoring_artifact_not_found",
        "That authoring artifact does not exist.".into(),
    )
}

// ----- sessions -----

pub async fn insert_session(
    c: &mut PgConnection,
    created_by: &str,
    title: &str,
    scope: &str,
) -> ApiResult<AuthoringSession> {
    Ok(sqlx::query_as::<_, AuthoringSession>(
        "INSERT INTO authoring_session (created_by, title, scope) VALUES ($1, $2, $3) \
         RETURNING id, tenant_id, created_by, title, scope, leaf_store_id, provider, created_at, updated_at",
    )
    .bind(created_by)
    .bind(title)
    .bind(scope)
    .fetch_one(c)
    .await?)
}

pub async fn list_sessions(c: &mut PgConnection) -> ApiResult<Vec<AuthoringSession>> {
    Ok(sqlx::query_as::<_, AuthoringSession>(
        "SELECT id, tenant_id, created_by, title, scope, leaf_store_id, provider, created_at, updated_at \
         FROM authoring_session ORDER BY created_at DESC, id DESC",
    )
    .fetch_all(c)
    .await?)
}

pub async fn get_session(c: &mut PgConnection, id: Uuid) -> ApiResult<AuthoringSession> {
    sqlx::query_as::<_, AuthoringSession>(
        "SELECT id, tenant_id, created_by, title, scope, leaf_store_id, provider, created_at, updated_at \
         FROM authoring_session WHERE id = $1",
    )
    .bind(id)
    .fetch_optional(c)
    .await?
    .ok_or_else(session_not_found)
}

pub async fn touch_session(c: &mut PgConnection, id: Uuid) -> ApiResult<()> {
    sqlx::query("UPDATE authoring_session SET updated_at = now() WHERE id = $1")
        .bind(id)
        .execute(c)
        .await?;
    Ok(())
}

pub async fn set_session_provider(
    c: &mut PgConnection,
    id: Uuid,
    provider: &Value,
) -> ApiResult<()> {
    sqlx::query("UPDATE authoring_session SET provider = $2, updated_at = now() WHERE id = $1")
        .bind(id)
        .bind(provider)
        .execute(c)
        .await?;
    Ok(())
}

pub async fn set_session_leaf_store(
    c: &mut PgConnection,
    id: Uuid,
    leaf_store_id: Uuid,
) -> ApiResult<()> {
    sqlx::query(
        "UPDATE authoring_session SET leaf_store_id = $2, updated_at = now() WHERE id = $1",
    )
    .bind(id)
    .bind(leaf_store_id)
    .execute(c)
    .await?;
    Ok(())
}

// ----- turns -----

/// Lock the session row for the rest of the transaction so two concurrent writers (two sends, or
/// an admin turn and an engine final write) cannot allocate the same `ord`. Released at commit.
pub async fn lock_session_for_turn(c: &mut PgConnection, session_id: Uuid) -> ApiResult<()> {
    sqlx::query("SELECT 1 FROM authoring_session WHERE id = $1 FOR UPDATE")
        .bind(session_id)
        .execute(c)
        .await?;
    Ok(())
}

/// Claim the session's single running turn slot. Returns the fresh turn token when claimed, or `None`
/// when another turn is already active (a claim older than five minutes is considered abandoned and taken
/// over). One conditional `UPDATE … RETURNING`: no lost updates between concurrent claimers. Released by
/// [`clear_turn`] (with the same token) when the turn ends, whether it succeeded or failed.
pub async fn begin_turn(c: &mut PgConnection, session_id: Uuid) -> ApiResult<Option<Uuid>> {
    let token = Uuid::now_v7();
    Ok(sqlx::query_scalar(
        "UPDATE authoring_session SET turn_started_at = now(), turn_token = $2 \
          WHERE id = $1 AND (turn_started_at IS NULL OR turn_started_at < now() - interval '5 minutes') \
         RETURNING turn_token",
    )
    .bind(session_id)
    .bind(token)
    .fetch_optional(c)
    .await?)
}

/// Release the turn slot only when `token` is still its holder (a taken-over claim stays with the new holder).
pub async fn clear_turn(c: &mut PgConnection, session_id: Uuid, token: Uuid) -> ApiResult<()> {
    sqlx::query(
        "UPDATE authoring_session SET turn_started_at = NULL, turn_token = NULL \
          WHERE id = $1 AND turn_token = $2",
    )
    .bind(session_id)
    .bind(token)
    .execute(c)
    .await?;
    Ok(())
}

/// Refresh the slot's heartbeat while the holder still owns `token`. A lost lease (the claim was taken
/// over or cleared) is `409 turn_lost`, so the caller can stop before writing on someone else's turn.
pub async fn touch_turn(c: &mut PgConnection, session_id: Uuid, token: Uuid) -> ApiResult<()> {
    let n = sqlx::query(
        "UPDATE authoring_session SET turn_started_at = now() WHERE id = $1 AND turn_token = $2",
    )
    .bind(session_id)
    .bind(token)
    .execute(c)
    .await?
    .rows_affected();
    if n == 0 {
        return Err(ApiError::Conflict(
            "turn_lost",
            "This turn no longer holds the session slot.".into(),
        ));
    }
    Ok(())
}

pub async fn next_turn_ord(c: &mut PgConnection, session_id: Uuid) -> ApiResult<i32> {
    let ord: i32 = sqlx::query_scalar(
        "SELECT COALESCE(MAX(ord), 0) + 1 FROM authoring_turn WHERE session_id = $1",
    )
    .bind(session_id)
    .fetch_one(c)
    .await?;
    Ok(ord)
}

#[allow(clippy::too_many_arguments)]
pub async fn insert_turn(
    c: &mut PgConnection,
    session_id: Uuid,
    ord: i32,
    role: &str,
    text: &str,
    attachments: &[Uuid],
    tool_calls: &Value,
    candidates: &Value,
    tokens_in: i32,
    tokens_out: i32,
    provider: Option<&str>,
    model: Option<&str>,
    funding: Option<&str>,
) -> ApiResult<AuthoringTurn> {
    Ok(sqlx::query_as::<_, AuthoringTurn>(
        "INSERT INTO authoring_turn \
         (session_id, ord, role, text, attachments, tool_calls, candidates, tokens_in, tokens_out, provider, model, funding) \
         VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12) \
         RETURNING id, tenant_id, session_id, ord, role, text, attachments, tool_calls, candidates, tokens_in, tokens_out, \
                   provider, model, funding, created_at",
    )
    .bind(session_id)
    .bind(ord)
    .bind(role)
    .bind(text)
    .bind(attachments)
    .bind(tool_calls)
    .bind(candidates)
    .bind(tokens_in)
    .bind(tokens_out)
    .bind(provider)
    .bind(model)
    .bind(funding)
    .fetch_one(c)
    .await?)
}

pub async fn list_turns(c: &mut PgConnection, session_id: Uuid) -> ApiResult<Vec<AuthoringTurn>> {
    Ok(sqlx::query_as::<_, AuthoringTurn>(
        "SELECT id, tenant_id, session_id, ord, role, text, attachments, tool_calls, candidates, tokens_in, tokens_out, \
                provider, model, funding, created_at \
         FROM authoring_turn WHERE session_id = $1 ORDER BY ord, id",
    )
    .bind(session_id)
    .fetch_all(c)
    .await?)
}

// ----- questions -----

pub async fn insert_question(
    c: &mut PgConnection,
    session_id: Uuid,
    field: &str,
    prompt: &str,
    blocking: bool,
) -> ApiResult<AuthoringQuestion> {
    // The unique (tenant, session, md5(prompt)) index makes a repeated prompt idempotent: return the
    // existing row unchanged instead of inserting a second doubt.
    let inserted: Option<AuthoringQuestion> = sqlx::query_as::<_, AuthoringQuestion>(
        "INSERT INTO authoring_question (session_id, field, prompt, blocking) VALUES ($1, $2, $3, $4) \
         ON CONFLICT DO NOTHING \
         RETURNING id, tenant_id, session_id, field, prompt, blocking, state, answer, answered_by, answered_at, \
                   created_at",
    )
    .bind(session_id)
    .bind(field)
    .bind(prompt)
    .bind(blocking)
    .fetch_optional(&mut *c)
    .await?;
    if let Some(q) = inserted {
        return Ok(q);
    }
    sqlx::query_as::<_, AuthoringQuestion>(
        "SELECT id, tenant_id, session_id, field, prompt, blocking, state, answer, answered_by, answered_at, \
                created_at \
         FROM authoring_question WHERE session_id = $1 AND prompt = $2 ORDER BY created_at, id LIMIT 1",
    )
    .bind(session_id)
    .bind(prompt)
    .fetch_optional(&mut *c)
    .await?
    .ok_or_else(question_not_found)
}

pub async fn list_questions(
    c: &mut PgConnection,
    session_id: Uuid,
) -> ApiResult<Vec<AuthoringQuestion>> {
    Ok(sqlx::query_as::<_, AuthoringQuestion>(
        "SELECT id, tenant_id, session_id, field, prompt, blocking, state, answer, answered_by, answered_at, \
                created_at \
         FROM authoring_question WHERE session_id = $1 ORDER BY created_at, id",
    )
    .bind(session_id)
    .fetch_all(c)
    .await?)
}

pub async fn get_question(
    c: &mut PgConnection,
    session_id: Uuid,
    qid: Uuid,
) -> ApiResult<AuthoringQuestion> {
    sqlx::query_as::<_, AuthoringQuestion>(
        "SELECT id, tenant_id, session_id, field, prompt, blocking, state, answer, answered_by, answered_at, \
                created_at \
         FROM authoring_question WHERE session_id = $1 AND id = $2",
    )
    .bind(session_id)
    .bind(qid)
    .fetch_optional(c)
    .await?
    .ok_or_else(question_not_found)
}

/// Record an answer or a waiver on an `asked` question. A question that is already answered or
/// waived is returned unchanged (idempotent read-back).
pub async fn resolve_question(
    c: &mut PgConnection,
    session_id: Uuid,
    qid: Uuid,
    waive: bool,
    answer: Option<&str>,
    by: &str,
) -> ApiResult<AuthoringQuestion> {
    let current = get_question(c, session_id, qid).await?;
    if current.state != "asked" {
        return Ok(current);
    }
    let state = if waive { "waived" } else { "answered" };
    let text = if waive {
        None
    } else {
        Some(answer.unwrap_or_default().trim())
    };
    // Conditional update: of two concurrent resolutions (answer vs waive) only the first one
    // changes the asked row; the loser reads the winner's final row back.
    let updated: Option<AuthoringQuestion> = sqlx::query_as::<_, AuthoringQuestion>(
        "UPDATE authoring_question SET state = $3, answer = $4, answered_by = $5, answered_at = now() \
         WHERE session_id = $1 AND id = $2 AND state = 'asked' \
         RETURNING id, tenant_id, session_id, field, prompt, blocking, state, answer, answered_by, answered_at, \
                   created_at",
    )
    .bind(session_id)
    .bind(qid)
    .bind(state)
    .bind(text)
    .bind(by)
    .fetch_optional(&mut *c)
    .await?;
    match updated {
        Some(q) => Ok(q),
        None => get_question(&mut *c, session_id, qid).await,
    }
}

pub async fn open_blocking_question_ids(
    c: &mut PgConnection,
    session_id: Uuid,
) -> ApiResult<Vec<Uuid>> {
    Ok(sqlx::query_scalar(
        "SELECT id FROM authoring_question \
         WHERE session_id = $1 AND blocking AND state = 'asked' ORDER BY created_at, id",
    )
    .bind(session_id)
    .fetch_all(c)
    .await?)
}

pub async fn waived_question_ids(c: &mut PgConnection, session_id: Uuid) -> ApiResult<Vec<Uuid>> {
    Ok(sqlx::query_scalar(
        "SELECT id FROM authoring_question WHERE session_id = $1 AND state = 'waived' ORDER BY created_at, id",
    )
    .bind(session_id)
    .fetch_all(c)
    .await?)
}

// ----- artifacts -----

#[allow(clippy::too_many_arguments)]
pub async fn insert_artifact(
    c: &mut PgConnection,
    session_id: Uuid,
    file_name: &str,
    ext: &str,
    bytes: i64,
    content_type: Option<&str>,
    state: &str,
    leaf_store_id: Option<Uuid>,
) -> ApiResult<AuthoringArtifact> {
    Ok(sqlx::query_as::<_, AuthoringArtifact>(
        "INSERT INTO authoring_artifact \
         (session_id, file_name, ext, bytes, content_type, state, leaf_store_id) \
         VALUES ($1, $2, $3, $4, $5, $6, $7) \
         RETURNING id, tenant_id, session_id, file_name, ext, bytes, content_type, state, strata_ingest_job_id, \
                   leaf_store_id, document_ids, topic_keys, passages, error, created_at, updated_at",
    )
    .bind(session_id)
    .bind(file_name)
    .bind(ext)
    .bind(bytes)
    .bind(content_type)
    .bind(state)
    .bind(leaf_store_id)
    .fetch_one(c)
    .await?)
}

pub async fn get_artifact(
    c: &mut PgConnection,
    session_id: Uuid,
    id: Uuid,
) -> ApiResult<AuthoringArtifact> {
    sqlx::query_as::<_, AuthoringArtifact>(
        "SELECT id, tenant_id, session_id, file_name, ext, bytes, content_type, state, strata_ingest_job_id, \
                leaf_store_id, document_ids, topic_keys, passages, error, created_at, updated_at \
         FROM authoring_artifact WHERE session_id = $1 AND id = $2",
    )
    .bind(session_id)
    .bind(id)
    .fetch_optional(c)
    .await?
    .ok_or_else(artifact_not_found)
}

pub async fn list_artifacts(
    c: &mut PgConnection,
    session_id: Uuid,
) -> ApiResult<Vec<AuthoringArtifact>> {
    Ok(sqlx::query_as::<_, AuthoringArtifact>(
        "SELECT id, tenant_id, session_id, file_name, ext, bytes, content_type, state, strata_ingest_job_id, \
                leaf_store_id, document_ids, topic_keys, passages, error, created_at, updated_at \
         FROM authoring_artifact WHERE session_id = $1 ORDER BY created_at, id",
    )
    .bind(session_id)
    .fetch_all(c)
    .await?)
}

/// Replace an artifact's ingest progress (state, ingest job, documents, passages, error).
#[allow(clippy::too_many_arguments)]
pub async fn update_artifact(
    c: &mut PgConnection,
    id: Uuid,
    state: &str,
    strata_ingest_job_id: Option<Uuid>,
    document_ids: &[Uuid],
    topic_keys: &[String],
    passages: &Value,
    error: Option<&str>,
) -> ApiResult<AuthoringArtifact> {
    Ok(sqlx::query_as::<_, AuthoringArtifact>(
        "UPDATE authoring_artifact \
         SET state = $2, strata_ingest_job_id = $3, document_ids = $4, topic_keys = $5, passages = $6, \
             error = $7, updated_at = now() \
         WHERE id = $1 \
         RETURNING id, tenant_id, session_id, file_name, ext, bytes, content_type, state, strata_ingest_job_id, \
                   leaf_store_id, document_ids, topic_keys, passages, error, created_at, updated_at",
    )
    .bind(id)
    .bind(state)
    .bind(strata_ingest_job_id)
    .bind(document_ids)
    .bind(topic_keys)
    .bind(passages)
    .bind(error)
    .fetch_one(c)
    .await?)
}

// ----- proposals -----

/// Attach the session's current question state (blocking `asked` and `waived` ids) to a proposal.
async fn with_question_state(
    c: &mut PgConnection,
    mut proposal: AuthoringProposal,
) -> ApiResult<AuthoringProposal> {
    let open = open_blocking_question_ids(&mut *c, proposal.session_id).await?;
    let waived = waived_question_ids(&mut *c, proposal.session_id).await?;
    proposal.open_question_ids = open;
    proposal.waived_question_ids = waived;
    Ok(proposal)
}

#[allow(clippy::too_many_arguments)]
pub async fn insert_proposal(
    c: &mut PgConnection,
    session_id: Uuid,
    job_id: Option<Uuid>,
    kind: &str,
    area: &str,
    page: &str,
    target_kind: &str,
    payload: &Value,
) -> ApiResult<AuthoringProposal> {
    let proposal = sqlx::query_as::<_, AuthoringProposal>(
        "INSERT INTO authoring_proposal \
         (session_id, job_id, kind, area, page, target_kind, payload) \
         VALUES ($1, $2, $3, $4, $5, $6, $7) \
         RETURNING id, tenant_id, session_id, job_id, kind, area, page, target_kind, payload, state, accepted_by, \
                   accepted_at, ledger_id, result, created_at",
    )
    .bind(session_id)
    .bind(job_id)
    .bind(kind)
    .bind(area)
    .bind(page)
    .bind(target_kind)
    .bind(payload)
    .fetch_one(&mut *c)
    .await?;
    with_question_state(c, proposal).await
}

pub async fn list_proposals(
    c: &mut PgConnection,
    session_id: Uuid,
) -> ApiResult<Vec<AuthoringProposal>> {
    let mut rows = sqlx::query_as::<_, AuthoringProposal>(
        "SELECT id, tenant_id, session_id, job_id, kind, area, page, target_kind, payload, state, accepted_by, \
                accepted_at, ledger_id, result, created_at \
         FROM authoring_proposal WHERE session_id = $1 ORDER BY created_at, id",
    )
    .bind(session_id)
    .fetch_all(&mut *c)
    .await?;
    let open = open_blocking_question_ids(&mut *c, session_id).await?;
    let waived = waived_question_ids(&mut *c, session_id).await?;
    for proposal in &mut rows {
        proposal.open_question_ids = open.clone();
        proposal.waived_question_ids = waived.clone();
    }
    Ok(rows)
}

pub async fn get_proposal(c: &mut PgConnection, id: Uuid) -> ApiResult<AuthoringProposal> {
    let proposal = sqlx::query_as::<_, AuthoringProposal>(
        "SELECT id, tenant_id, session_id, job_id, kind, area, page, target_kind, payload, state, accepted_by, \
                accepted_at, ledger_id, result, created_at \
         FROM authoring_proposal WHERE id = $1",
    )
    .bind(id)
    .fetch_optional(&mut *c)
    .await?
    .ok_or_else(proposal_not_found)?;
    with_question_state(c, proposal).await
}

pub async fn mark_proposal_accepted(
    c: &mut PgConnection,
    id: Uuid,
    by: &str,
    ledger_id: Option<i64>,
    result: &Value,
) -> ApiResult<AuthoringProposal> {
    let proposal = sqlx::query_as::<_, AuthoringProposal>(
        "UPDATE authoring_proposal SET state = 'accepted', accepted_by = $2, accepted_at = now(), ledger_id = $3, \
                result = $4 \
         WHERE id = $1 \
         RETURNING id, tenant_id, session_id, job_id, kind, area, page, target_kind, payload, state, accepted_by, \
                   accepted_at, ledger_id, result, created_at",
    )
    .bind(id)
    .bind(by)
    .bind(ledger_id)
    .bind(result)
    .fetch_one(&mut *c)
    .await?;
    with_question_state(c, proposal).await
}

/// Attach the job a `create_job` proposal created (before marking it accepted).
pub async fn set_proposal_job(c: &mut PgConnection, id: Uuid, job_id: Uuid) -> ApiResult<()> {
    sqlx::query("UPDATE authoring_proposal SET job_id = $2 WHERE id = $1")
        .bind(id)
        .bind(job_id)
        .execute(c)
        .await?;
    Ok(())
}

// ----- portfolio recommendations -----

pub async fn list_recommendations(c: &mut PgConnection) -> ApiResult<Vec<AuthoringRecommendation>> {
    Ok(sqlx::query_as::<_, AuthoringRecommendation>(
        "SELECT id, tenant_id, kind, job_ids, evidence, status, created_at, updated_at \
         FROM authoring_recommendation WHERE status = 'open' ORDER BY created_at DESC, id DESC",
    )
    .fetch_all(c)
    .await?)
}

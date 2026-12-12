//! Persistence for A2UI surfaces (web presence, migration 0268): one row per conversation surface holding its
//! cumulative envelope list, base first. The client renders it; a reconnect replays it; an inbound card action is
//! validated against it. Nothing here renders or interprets the envelopes — that is [`crate::interaction::a2ui`].
use serde_json::Value;
use uuid::Uuid;

use super::store;
use crate::error::ApiResult;
use crate::interaction::a2ui::SurfaceSnapshot;
use crate::state::AppState;

/// Write `operations` as the surface's current cumulative envelope list, creating it when absent.
pub async fn upsert(
    st: &AppState,
    tenant: Uuid,
    job_id: Uuid,
    conversation_id: &str,
    surface_id: &str,
    operations: &Value,
) -> ApiResult<()> {
    let mut tx = store::begin_job(&st.db, tenant, job_id).await?;
    sqlx::query(
        "INSERT INTO conversation_surface (tenant_id, job_id, conversation_id, surface_id, operations, updated_at) \
         VALUES (app_current_tenant(), app_current_job(), $1, $2, $3, now()) \
         ON CONFLICT (tenant_id, job_id, conversation_id, surface_id) \
         DO UPDATE SET operations = EXCLUDED.operations, updated_at = now()",
    )
    .bind(conversation_id)
    .bind(surface_id)
    .bind(operations)
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;
    Ok(())
}

/// The conversation's surfaces, oldest first: a reconnect replays them before any text.
pub async fn load(
    st: &AppState,
    tenant: Uuid,
    job_id: Uuid,
    conversation_id: &str,
) -> ApiResult<Vec<SurfaceSnapshot>> {
    let mut tx = store::begin_job(&st.db, tenant, job_id).await?;
    let rows: Vec<(String, Value)> = sqlx::query_as(
        "SELECT surface_id, operations FROM conversation_surface \
         WHERE conversation_id = $1 ORDER BY updated_at, surface_id",
    )
    .bind(conversation_id)
    .fetch_all(&mut *tx)
    .await?;
    tx.commit().await?;
    Ok(rows
        .into_iter()
        .map(|(surface_id, operations)| SurfaceSnapshot {
            surface_id,
            operations: operations.as_array().cloned().unwrap_or_default(),
        })
        .collect())
}

/// One surface's envelopes, or `None` when this conversation never received it.
pub async fn load_one(
    st: &AppState,
    tenant: Uuid,
    job_id: Uuid,
    conversation_id: &str,
    surface_id: &str,
) -> ApiResult<Option<SurfaceSnapshot>> {
    let mut tx = store::begin_job(&st.db, tenant, job_id).await?;
    let row: Option<(String, Value)> = sqlx::query_as(
        "SELECT surface_id, operations FROM conversation_surface \
         WHERE conversation_id = $1 AND surface_id = $2",
    )
    .bind(conversation_id)
    .bind(surface_id)
    .fetch_optional(&mut *tx)
    .await?;
    tx.commit().await?;
    Ok(row.map(|(surface_id, operations)| SurfaceSnapshot {
        surface_id,
        operations: operations.as_array().cloned().unwrap_or_default(),
    }))
}

/// Forget a surface (its `deleteSurface` envelope). A missing row is not an error: the surface may never have been
/// stored, or a duplicate delete arrived after the first.
pub async fn remove(
    st: &AppState,
    tenant: Uuid,
    job_id: Uuid,
    conversation_id: &str,
    surface_id: &str,
) -> ApiResult<()> {
    let mut tx = store::begin_job(&st.db, tenant, job_id).await?;
    sqlx::query("DELETE FROM conversation_surface WHERE conversation_id = $1 AND surface_id = $2")
        .bind(conversation_id)
        .bind(surface_id)
        .execute(&mut *tx)
        .await?;
    tx.commit().await?;
    Ok(())
}

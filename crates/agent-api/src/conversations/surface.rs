//! Persistence for A2UI surfaces (web presence, migration 0270): one row per conversation surface holding its
//! cumulative envelope list, base first. The client renders it; a reconnect replays it; an inbound card action is
//! validated against it. Nothing here renders or interprets the envelopes — that is [`crate::interaction::a2ui`].
//!
//! Hardening on this boundary:
//! - reads validate every stored row through [`validate_surface_operations`] and skip (log) an invalid one, so a
//!   damaged or hand-written row can never be replayed, served or used to validate an action;
//! - each conversation keeps at most [`MAX_SURFACES_PER_CONVERSATION`] surfaces and surfaces older than
//!   [`SURFACE_TTL_DAYS`] are expired: enforced on write (pruned) and on read (hidden), consistently;
//! - [`apply`] reduces a frame's envelopes through [`SurfaceAccumulator`] against the stored base before writing
//!   and publishing, so a patch never overwrites the base, a repeated `createSurface` replaces it, and
//!   `deleteSurface` removes the row — the same semantics the widget applies (`webchat_surface.js`).
use serde_json::{Value, json};
use sqlx::PgConnection;
use uuid::Uuid;

use super::store;
use crate::error::{ApiError, ApiResult};
use crate::interaction::a2ui::{SurfaceAccumulator, SurfaceSnapshot, validate_surface_operations};
use crate::state::AppState;

/// Most surfaces one conversation keeps; the oldest are pruned on store and hidden on replay.
pub const MAX_SURFACES_PER_CONVERSATION: usize = 50;
/// Stored surfaces older than this are expired: hidden on read and pruned on store.
pub const SURFACE_TTL_DAYS: i32 = 30;

/// What applying one frame's envelopes did to a stored surface (pure; see [`reduce`]).
#[derive(Clone, Debug, PartialEq)]
pub enum SurfaceUpdate {
    /// The surface's new cumulative envelope list (base first).
    Snapshot(Vec<Value>),
    /// The surface was deleted.
    Deleted,
    /// Nothing changed (empty frame or a patch with no stored base; the widget drops it too).
    Noop,
}

/// Reduce an existing stored surface plus a frame's envelopes through [`SurfaceAccumulator`]. A repeated
/// `createSurface` replaces the surface, `updateComponents`/`updateDataModel` append to the stored base,
/// `deleteSurface` removes it, and a patch with no base is dropped. A frame naming another surface is refused
/// (one frame belongs to one surface id).
pub fn reduce(
    existing: Option<SurfaceSnapshot>,
    conversation_id: &str,
    surface_id: &str,
    payload: &[Value],
) -> Result<SurfaceUpdate, String> {
    let mut acc = SurfaceAccumulator::new();
    if let Some(existing) = existing {
        acc.seed(conversation_id, std::iter::once(existing));
    }
    let applied = acc.apply(conversation_id, &Value::Array(payload.to_vec()));
    if applied.snapshots.iter().any(|s| s.surface_id != surface_id)
        || applied.deleted.iter().any(|id| id != surface_id)
    {
        return Err(format!(
            "a surface frame for {surface_id} names another surface"
        ));
    }
    if let Some(snapshot) = applied
        .snapshots
        .into_iter()
        .find(|s| s.surface_id == surface_id)
    {
        return Ok(SurfaceUpdate::Snapshot(snapshot.operations));
    }
    if applied.deleted.iter().any(|id| id == surface_id) {
        return Ok(SurfaceUpdate::Deleted);
    }
    Ok(SurfaceUpdate::Noop)
}

/// Read a stored row's operations and validate them; an invalid row is logged and dropped, never served.
fn valid_operations(surface_id: &str, operations: &Value) -> Option<Vec<Value>> {
    let Some(array) = operations.as_array() else {
        tracing::warn!(
            surface_id,
            "stored_surface_invalid: operations is not an array"
        );
        return None;
    };
    match validate_surface_operations(surface_id, array) {
        Ok(()) => Some(array.clone()),
        Err(reason) => {
            tracing::warn!(surface_id, error = %reason, "stored_surface_invalid");
            None
        }
    }
}

fn checked_operations(surface_id: &str, operations: &Value) -> ApiResult<Vec<Value>> {
    let Some(array) = operations.as_array() else {
        return Err(ApiError::Unprocessable(
            "invalid_surface",
            format!("surface {surface_id}: operations is an array"),
        ));
    };
    validate_surface_operations(surface_id, array)
        .map_err(|e| ApiError::Unprocessable("invalid_surface", e))?;
    Ok(array.clone())
}

/// Write `operations` as the surface's current cumulative envelope list, creating it when absent, then prune the
/// conversation to the expiry/count caps. The caller's `conn` is a job-scoped transaction.
async fn write_snapshot(
    conn: &mut PgConnection,
    conversation_id: &str,
    surface_id: &str,
    operations: &[Value],
) -> ApiResult<()> {
    sqlx::query(
        "INSERT INTO conversation_surface (tenant_id, job_id, conversation_id, surface_id, operations, updated_at) \
         VALUES (app_current_tenant(), app_current_job(), $1, $2, $3, now()) \
         ON CONFLICT (tenant_id, job_id, conversation_id, surface_id) \
         DO UPDATE SET operations = EXCLUDED.operations, updated_at = now()",
    )
    .bind(conversation_id)
    .bind(surface_id)
    .bind(Value::Array(operations.to_vec()))
    .execute(&mut *conn)
    .await?;
    sqlx::query(
        "DELETE FROM conversation_surface \
          WHERE conversation_id = $1 AND updated_at < now() - make_interval(days => $2)",
    )
    .bind(conversation_id)
    .bind(SURFACE_TTL_DAYS)
    .execute(&mut *conn)
    .await?;
    sqlx::query(
        "DELETE FROM conversation_surface \
          WHERE conversation_id = $1 \
            AND surface_id NOT IN ( \
                SELECT surface_id FROM conversation_surface \
                 WHERE conversation_id = $1 \
                 ORDER BY updated_at DESC, surface_id DESC \
                 LIMIT $2)",
    )
    .bind(conversation_id)
    .bind(MAX_SURFACES_PER_CONVERSATION as i64)
    .execute(&mut *conn)
    .await?;
    Ok(())
}

/// Write `operations` as the surface's current cumulative envelope list, creating it when absent.
pub async fn upsert(
    st: &AppState,
    tenant: Uuid,
    job_id: Uuid,
    conversation_id: &str,
    surface_id: &str,
    operations: &Value,
) -> ApiResult<()> {
    let operations = checked_operations(surface_id, operations)?;
    let mut tx = store::begin_job(&st.db, tenant, job_id).await?;
    write_snapshot(&mut *tx, conversation_id, surface_id, &operations).await?;
    tx.commit().await?;
    Ok(())
}

/// Apply one frame's envelopes to the stored surface in one transaction: reduce with the accumulator, validate
/// the resulting cumulative surface, then upsert (snapshot) or delete (deleteSurface). Returns the envelope list to
/// publish on the live stream (`None` when nothing changed, e.g. a patch with no base) — a store failure returns an
/// error and the caller must not publish the frame.
pub async fn apply(
    st: &AppState,
    tenant: Uuid,
    job_id: Uuid,
    conversation_id: &str,
    surface_id: &str,
    payload: &[Value],
) -> ApiResult<Option<Value>> {
    let mut tx = store::begin_job(&st.db, tenant, job_id).await?;
    let row: Option<(String, Value)> = sqlx::query_as(
        "SELECT surface_id, operations FROM conversation_surface \
          WHERE conversation_id = $1 AND surface_id = $2 \
            AND updated_at >= now() - make_interval(days => $3)",
    )
    .bind(conversation_id)
    .bind(surface_id)
    .bind(SURFACE_TTL_DAYS)
    .fetch_optional(&mut *tx)
    .await?;
    let existing = row.and_then(|(surface_id, operations)| {
        valid_operations(&surface_id, &operations).map(|operations| SurfaceSnapshot {
            surface_id,
            operations,
        })
    });
    let update = reduce(existing, conversation_id, surface_id, payload)
        .map_err(|e| ApiError::Unprocessable("invalid_surface", e))?;
    let to_publish = match update {
        SurfaceUpdate::Snapshot(operations) => {
            validate_surface_operations(surface_id, &operations)
                .map_err(|e| ApiError::Unprocessable("invalid_surface", e))?;
            write_snapshot(&mut *tx, conversation_id, surface_id, &operations).await?;
            Value::Array(operations)
        }
        SurfaceUpdate::Deleted => {
            sqlx::query(
                "DELETE FROM conversation_surface WHERE conversation_id = $1 AND surface_id = $2",
            )
            .bind(conversation_id)
            .bind(surface_id)
            .execute(&mut *tx)
            .await?;
            json!([{"deleteSurface": {"surfaceId": surface_id}}])
        }
        SurfaceUpdate::Noop => {
            tx.commit().await?;
            return Ok(None);
        }
    };
    tx.commit().await?;
    Ok(Some(to_publish))
}

/// The conversation's valid, live surfaces, oldest first: a reconnect replays them before any text.
pub async fn load(
    st: &AppState,
    tenant: Uuid,
    job_id: Uuid,
    conversation_id: &str,
) -> ApiResult<Vec<SurfaceSnapshot>> {
    let mut tx = store::begin_job(&st.db, tenant, job_id).await?;
    let surfaces = load_conn(&mut *tx, conversation_id).await?;
    tx.commit().await?;
    Ok(surfaces)
}

/// [`load`] on a caller's job-scoped connection (the export sweeper reads in its own transaction).
pub async fn load_conn(
    conn: &mut PgConnection,
    conversation_id: &str,
) -> ApiResult<Vec<SurfaceSnapshot>> {
    let rows: Vec<(String, Value)> = sqlx::query_as(
        "SELECT surface_id, operations FROM ( \
             SELECT surface_id, operations, updated_at \
               FROM conversation_surface \
              WHERE conversation_id = $1 \
                AND updated_at >= now() - make_interval(days => $2) \
              ORDER BY updated_at DESC, surface_id DESC \
              LIMIT $3 \
         ) recent ORDER BY recent.updated_at, recent.surface_id",
    )
    .bind(conversation_id)
    .bind(SURFACE_TTL_DAYS)
    .bind(MAX_SURFACES_PER_CONVERSATION as i64)
    .fetch_all(&mut *conn)
    .await?;
    Ok(rows
        .into_iter()
        .filter_map(|(surface_id, operations)| {
            valid_operations(&surface_id, &operations).map(|operations| SurfaceSnapshot {
                surface_id,
                operations,
            })
        })
        .collect())
}

/// One valid, live surface's envelopes, or `None` when this conversation never received it (or its stored row is
/// invalid or expired).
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
         WHERE conversation_id = $1 AND surface_id = $2 \
           AND updated_at >= now() - make_interval(days => $3)",
    )
    .bind(conversation_id)
    .bind(surface_id)
    .bind(SURFACE_TTL_DAYS)
    .fetch_optional(&mut *tx)
    .await?;
    tx.commit().await?;
    Ok(row.and_then(|(surface_id, operations)| {
        valid_operations(&surface_id, &operations).map(|operations| SurfaceSnapshot {
            surface_id,
            operations,
        })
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

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn base(surface_id: &str) -> SurfaceSnapshot {
        SurfaceSnapshot {
            surface_id: surface_id.to_string(),
            operations: vec![json!({"createSurface": {"surfaceId": surface_id}})],
        }
    }

    #[test]
    fn create_replaces_and_patches_append_to_the_stored_base() {
        let existing = Some(base("card"));
        let created = reduce(
            None,
            "c1",
            "card",
            &[json!({"createSurface": {"surfaceId": "card"}})],
        )
        .unwrap();
        assert!(matches!(created, SurfaceUpdate::Snapshot(ops) if ops.len() == 1));
        let patch = json!({"updateDataModel": {"surfaceId": "card", "data": {"seats": 40}}});
        let updated = reduce(existing.clone(), "c1", "card", &[patch]).unwrap();
        assert!(
            matches!(updated, SurfaceUpdate::Snapshot(ops) if ops.len() == 2),
            "a patch keeps the base and appends"
        );
        let recreated = reduce(
            existing,
            "c1",
            "card",
            &[json!({"createSurface": {"surfaceId": "card"}})],
        )
        .unwrap();
        assert!(
            matches!(recreated, SurfaceUpdate::Snapshot(ops) if ops.len() == 1),
            "a repeated create replaces the base"
        );
    }

    #[test]
    fn patch_without_base_is_dropped_and_delete_removes() {
        let patch = json!({"updateComponents": {"surfaceId": "card", "components": []}});
        assert_eq!(
            reduce(None, "c1", "card", &[patch]).unwrap(),
            SurfaceUpdate::Noop
        );
        let deleted = reduce(
            Some(base("card")),
            "c1",
            "card",
            &[json!({"deleteSurface": {"surfaceId": "card"}})],
        )
        .unwrap();
        assert_eq!(deleted, SurfaceUpdate::Deleted);
        let unknown = reduce(
            None,
            "c1",
            "card",
            &[json!({"deleteSurface": {"surfaceId": "card"}})],
        )
        .unwrap();
        assert_eq!(unknown, SurfaceUpdate::Noop);
    }

    #[test]
    fn a_frame_naming_another_surface_is_refused() {
        let other = json!({"createSurface": {"surfaceId": "other"}});
        assert!(reduce(None, "c1", "card", &[other]).is_err());
        // delete then create of the same id ends with the new base
        let ops = vec![
            json!({"deleteSurface": {"surfaceId": "card"}}),
            json!({"createSurface": {"surfaceId": "card"}}),
        ];
        let replaced = reduce(Some(base("card")), "c1", "card", &ops).unwrap();
        assert!(matches!(replaced, SurfaceUpdate::Snapshot(ops) if ops.len() == 1));
    }
}

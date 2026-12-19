//! Withdrawing an approved-but-not-applied release (migration 0286).
//!
//! A mistaken approve leaves a release in `approved`, waiting for an apply that should never happen. Withdraw moves
//! it to `withdrawn`; only an `approved` release may be withdrawn. A `current` release is rolled back instead, an
//! `applied_earlier` one was already applied, and a `withdrawn` one is already withdrawn — each a 409 with its code.
//! The row stays for the audit trail (its snapshot, bundled drafts and release id are intact), but no apply, waiting
//! read, readiness check or release listing treats it as live, waiting or applicable.
use sqlx::PgConnection;

use crate::audit::{self, Event};
use crate::error::{ApiError, ApiResult};
use crate::release::summary;
use crate::tenancy::JobCtx;

/// Mark release `id` `withdrawn`, in the caller's job-scoped transaction (`design::ensure_job` already run).
/// 404 `release_not_found`; 409 `release_current`, `release_applied`, `release_withdrawn` or
/// `release_not_withdrawable`. Audited `release.withdrawn`.
pub async fn withdraw(c: &mut PgConnection, j: &JobCtx, id: &str) -> ApiResult<()> {
    let row: Option<(String,)> = sqlx::query_as(
        "SELECT state FROM job_release WHERE job_id = $1 AND release_id = $2 FOR UPDATE",
    )
    .bind(j.job_id)
    .bind(id)
    .fetch_optional(&mut *c)
    .await?;
    let Some((state,)) = row else {
        return Err(summary::release_not_found(id));
    };
    match state.as_str() {
        "approved" => {}
        "current" => {
            return Err(ApiError::Conflict(
                "release_current",
                format!(
                    "{id} is live in Production; roll back to another release instead of withdrawing it."
                ),
            ));
        }
        "applied_earlier" => {
            return Err(ApiError::Conflict(
                "release_applied",
                format!("{id} was applied before; it cannot be withdrawn."),
            ));
        }
        "withdrawn" => {
            return Err(ApiError::Conflict(
                "release_withdrawn",
                format!("{id} is already withdrawn."),
            ));
        }
        other => {
            return Err(ApiError::Conflict(
                "release_not_withdrawable",
                format!("{id} is {other} and cannot be withdrawn."),
            ));
        }
    }
    sqlx::query("UPDATE job_release SET state = 'withdrawn' WHERE job_id = $1 AND release_id = $2")
        .bind(j.job_id)
        .bind(id)
        .execute(&mut *c)
        .await?;
    audit::record(
        &mut *c,
        &j.t.actor(),
        Event::new("release.withdrawn", "release", id.to_string())
            .job(&j.job_key)
            .detail("release_id", id.to_string()),
    )
    .await?;
    Ok(())
}

//! Poppy retention (spec §5.3/§9; chat-bridge `purgeExpired`): one hourly sweep, no scheduler.
//!
//! RLS confines a plain DELETE to one tenant, so the sweep is the SECURITY DEFINER function
//! `agent_poppy_sweep` (migration 0273), the same shape as `agent_member_session_sweep`.
use std::time::Duration;

use sqlx::PgPool;

use crate::error::ApiResult;

/// Requests are kept this many days; a Session a day past its lifetime can only answer
/// `session_ended`, so it is dropped after that.
const REQUEST_DAYS: i32 = 7;
const SESSION_DAYS: i32 = 1;

pub async fn sweep(db: &PgPool) -> ApiResult<i64> {
    Ok(sqlx::query_scalar("SELECT agent_poppy_sweep($1, $2)")
        .bind(REQUEST_DAYS)
        .bind(SESSION_DAYS)
        .fetch_one(db)
        .await?)
}

/// Run [`sweep`] hourly, forever. A failure is logged and the loop continues.
pub fn spawn_sweep(db: PgPool) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        let mut t = tokio::time::interval(Duration::from_secs(3_600));
        t.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        loop {
            t.tick().await;
            match sweep(&db).await {
                Ok(n) => tracing::info!(deleted = n, "poppy_sweep"),
                Err(e) => tracing::warn!(error = %e, "poppy_sweep_failed"),
            }
        }
    })
}

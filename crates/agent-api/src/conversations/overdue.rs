//! Overdue handovers (#314): when no person answered a handed-over conversation by its first-response time, staff read
//! it in the Telegram topic the handover opened — once, and once more [`REPEAT_AFTER`] later if it is still unanswered.
//!
//! - Due: a production item of a non-demo tenant, still open, with no first response, past `first_response_due` (4 hours
//!   after it was queued when its job has no handover policy and so set none). Not a staff test chat's, also against the
//!   live release (`agent_handover_staff_test`, the card's own mark). An item that falls due while the job is closed
//!   waits for the next opening; it is not overdue before that.
//! - `agent_handover_overdue_total` rises by one per item, the moment it is first found overdue (`overdue_at`), whether
//!   or not a topic exists to post in: an alert on its increase fires for each item. No labels (never a tenant).
//!   `agent_handover_reminder_total{outcome}` counts what became of each look.
//! - Two reminders. The post is recorded before the edge is called; a timeout counts as posted, a refusal takes it back
//!   and is tried again. Telegram has no idempotency key: when it took the line and then answered with a server error,
//!   that try counts as refused and the same reminder can appear again. A rare double line is accepted over a lost one.
//! - One sweeper per replica claims due items through `agent_claim_handover_overdue` (0314; the
//!   [`super::worker_mirror`] claim shape). It ticks because nothing happens at the moment an item falls due.
//!
//! The reminder names the item and how long the customer has waited, never the customer or what they wrote.
use std::collections::BTreeMap;
use std::time::Duration;

use chrono::{DateTime, Utc};
use sqlx::{PgConnection, Row};
use uuid::Uuid;

use super::edge_link::NoteError;
use super::store;
use crate::design::{DesignOf, JobRef};
use crate::error::ApiResult;
use crate::handover::{hours, policy};
use crate::interaction::ConversationRef;
use crate::state::AppState;

/// How often the sweeper looks.
pub const SWEEP_EVERY: Duration = Duration::from_secs(30);
/// How long a claim holds an item: one edge call plus the reads and writes around it.
pub const LEASE: Duration = Duration::from_secs(120);
/// How long after the first reminder the second and last one is due.
pub const REPEAT_AFTER: Duration = Duration::from_secs(4 * 60 * 60);
/// Reminders per item.
pub const MAX_REMINDERS: i32 = 2;
/// The wait after a post the edge or Telegram did not take.
pub const RETRY_AFTER: Duration = Duration::from_secs(120);
/// Tries of one reminder before the item is `failed`.
pub const MAX_ATTEMPTS: i32 = 5;
/// Items one [`sweep_once`] claims at most.
pub const SWEEP_CAP: usize = 50;
/// Rises once per newly overdue item; no labels.
pub const OVERDUE_METRIC: &str = "agent_handover_overdue_total";

const _: () = assert!(LEASE.as_secs() > super::edge_link::NOTE_TIMEOUT.as_secs() + 30);

#[derive(sqlx::FromRow)]
struct Claimed {
    tenant_id: Uuid,
    job_id: Uuid,
    item_id: String,
    claim: Uuid,
}

/// Claim and handle due items one at a time, up to [`SWEEP_CAP`]; how many. One item's failure is logged (it keeps
/// its lease and is claimed again after it) and the rest go on.
pub async fn sweep_once(st: &AppState) -> ApiResult<usize> {
    let mut tried = 0;
    while tried < SWEEP_CAP {
        let row: Option<Claimed> = sqlx::query_as(
            "SELECT tenant_id, job_id, item_id, claim FROM agent_claim_handover_overdue(1, $1)",
        )
        .bind(i32::try_from(LEASE.as_secs()).unwrap_or(i32::MAX))
        .fetch_optional(&st.db)
        .await?;
        let Some(row) = row else {
            break;
        };
        tried += 1;
        match remind(st, &row).await {
            Ok(outcome) => {
                metrics::counter!("agent_handover_reminder_total", "outcome" => outcome)
                    .increment(1);
            }
            Err(e) => tracing::warn!(
                tenant = %row.tenant_id,
                item = %row.item_id,
                code = e.code(),
                "handover_reminder_failed"
            ),
        }
    }
    Ok(tried)
}

/// Handle one claimed item; the outcome's metric label.
async fn remind(st: &AppState, row: &Claimed) -> ApiResult<&'static str> {
    let mut tx = store::begin_job(&st.db, row.tenant_id, row.job_id).await?;
    // under its claim, and still unanswered: a reply between the claim and here ends it
    let Some(item) = sqlx::query(
        "SELECT h.conversation_id, h.queued_at, h.overdue_at, h.reminders_sent, now() AS now, j.key \
           FROM agent_handover_items h JOIN jobs j ON j.id = h.job_id \
          WHERE h.id = $1 AND h.reminder_claim = $2 AND h.reminder_state = 'pending' \
            AND h.first_response_at IS NULL AND h.closed_at IS NULL \
            FOR UPDATE OF h",
    )
    .bind(&row.item_id)
    .bind(row.claim)
    .fetch_optional(&mut *tx)
    .await?
    else {
        tx.commit().await?;
        return Ok("answered");
    };
    let now: DateTime<Utc> = item.get("now");
    let job = JobRef {
        id: row.job_id,
        key: item.get("key"),
    };
    let (hours_cfg, calendar) = policy::hours_of(&mut tx, &job, &DesignOf::Live).await?;
    if let Some(closed) =
        hours::closed_now(&mut tx, hours_cfg.as_ref(), calendar.as_ref(), now).await?
    {
        sqlx::query(
            "UPDATE agent_handover_items SET reminder_due_at = $3, reminder_claim = NULL \
              WHERE id = $1 AND reminder_claim = $2",
        )
        .bind(&row.item_id)
        .bind(row.claim)
        .bind(closed.next_open)
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;
        return Ok("closed_now");
    }
    let newly_overdue = item.get::<Option<DateTime<Utc>>, _>("overdue_at").is_none();
    let sent: i32 = item.get("reminders_sent");
    let target = target(&mut tx, item.get("conversation_id"), &row.item_id).await?;
    // The post is on record before it is made. The claim stays, for the outcome.
    let last = sent + 1 >= MAX_REMINDERS;
    let (state, error) = match &target {
        Ok(_) if last => ("done", None),
        Ok(_) => ("pending", None),
        Err(why) => ("failed", Some(*why)),
    };
    sqlx::query(
        "UPDATE agent_handover_items \
            SET overdue_at = COALESCE(overdue_at, now()), reminder_state = $3, reminder_error = $4, \
                reminders_sent = reminders_sent + $5, \
                reminder_due_at = now() + make_interval(secs => $6) \
          WHERE id = $1 AND reminder_claim = $2",
    )
    .bind(&row.item_id)
    .bind(row.claim)
    .bind(state)
    .bind(error)
    .bind(i32::from(target.is_ok()))
    .bind(REPEAT_AFTER.as_secs_f64())
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;
    if newly_overdue {
        metrics::counter!(OVERDUE_METRIC).increment(1);
    }
    let (thread, binding) = match target {
        Ok(t) => t,
        Err(why) => {
            tracing::warn!(tenant = %row.tenant_id, item = %row.item_id, why, "handover_reminder_nowhere");
            return Ok(why);
        }
    };
    let waited = (now - item.get::<DateTime<Utc>, _>("queued_at")).num_minutes();
    let text = reminder_text(&row.item_id, waited, last);
    let posted = match st.edge.clone() {
        Some(edge) => {
            edge.worker_note(row.tenant_id, row.job_id, &thread, binding, &text, false)
                .await
        }
        None => Err(NoteError::Retry("edge_not_configured")),
    };
    match posted {
        Ok(()) => posted_as(st, row, None).await?,
        // it may have been posted: never risk a third line
        Err(NoteError::Unknown) => posted_as(st, row, Some("delivery_unknown")).await?,
        Err(NoteError::Rejected(code)) => {
            // refused for good: no later try
            not_posted(st, row, code, 1).await?;
            return Ok("rejected");
        }
        Err(NoteError::Retry(code)) => {
            not_posted(st, row, code, MAX_ATTEMPTS).await?;
            return Ok("retry");
        }
    }
    Ok(if last { "repeated" } else { "sent" })
}

/// The recorded post stands; `error` when its outcome is unknown.
async fn posted_as(st: &AppState, row: &Claimed, error: Option<&'static str>) -> ApiResult<()> {
    let mut tx = store::begin_job(&st.db, row.tenant_id, row.job_id).await?;
    sqlx::query(
        "UPDATE agent_handover_items \
            SET reminder_claim = NULL, reminder_attempts = 0, reminder_error = $3 \
          WHERE id = $1 AND reminder_claim = $2",
    )
    .bind(&row.item_id)
    .bind(row.claim)
    .bind(error)
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;
    Ok(())
}

/// Nothing was posted: take the recorded post back and try again after [`RETRY_AFTER`], or end the item `failed` once
/// `max_attempts` tries are used.
async fn not_posted(
    st: &AppState,
    row: &Claimed,
    code: &'static str,
    max_attempts: i32,
) -> ApiResult<()> {
    let mut tx = store::begin_job(&st.db, row.tenant_id, row.job_id).await?;
    sqlx::query(
        "UPDATE agent_handover_items \
            SET reminders_sent = reminders_sent - 1, reminder_attempts = reminder_attempts + 1, \
                reminder_state = CASE WHEN reminder_attempts + 1 >= $4 THEN 'failed' ELSE 'pending' END, \
                reminder_due_at = now() + make_interval(secs => $5), \
                reminder_claim = NULL, reminder_error = $3 \
          WHERE id = $1 AND reminder_claim = $2",
    )
    .bind(&row.item_id)
    .bind(row.claim)
    .bind(code)
    .bind(max_attempts)
    .bind(RETRY_AFTER.as_secs_f64())
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;
    Ok(())
}

/// The Telegram topic the handover opened for the item and the binding that opened it, or why there is none.
async fn target(
    conn: &mut PgConnection,
    conversation_id: &str,
    item_id: &str,
) -> ApiResult<Result<(ConversationRef, Uuid), &'static str>> {
    let Some(r) = sqlx::query(
        "SELECT external_id, route FROM channel_conversation_refs \
          WHERE conversation_id = $1 AND item_id = $2 AND side = 'worker' AND channel = 'telegram' \
          ORDER BY updated_at DESC LIMIT 1",
    )
    .bind(conversation_id)
    .bind(item_id)
    .fetch_optional(&mut *conn)
    .await?
    else {
        return Ok(Err("no_thread"));
    };
    let route: BTreeMap<String, String> =
        serde_json::from_value(r.get::<serde_json::Value, _>("route")).unwrap_or_default();
    let opened_by = route
        .get("binding_id")
        .and_then(|b| Uuid::parse_str(b).ok());
    // the binding that opened the topic; a ref stored before the route carried it: the job's own
    let binding: Option<Uuid> = sqlx::query_scalar(
        "SELECT id FROM connector_bindings \
          WHERE job_id = app_current_job() AND kind = 'telegram' AND side = 'worker' AND enabled \
            AND verified_at IS NOT NULL AND ($1::uuid IS NULL OR id = $1) \
          ORDER BY created_at LIMIT 1",
    )
    .bind(opened_by)
    .fetch_optional(&mut *conn)
    .await?;
    Ok(match binding {
        Some(b) => Ok((
            ConversationRef {
                channel: "telegram".into(),
                id: r.get("external_id"),
                route,
            },
            b,
        )),
        None => Err("no_binding"),
    })
}

/// The line staff read. No customer data.
pub fn reminder_text(item_id: &str, waited_minutes: i64, last: bool) -> String {
    let waited = policy::duration(waited_minutes.max(1));
    if last {
        format!(
            "⏰ Still waiting: nobody has answered this chat for {waited} ({item_id}). This is the last reminder."
        )
    } else {
        format!("⏰ Overdue: nobody has answered this chat for {waited} ({item_id}).")
    }
}

/// Start the sweeper: [`sweep_once`] every [`SWEEP_EVERY`].
pub fn spawn(st: AppState) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        let mut tick = tokio::time::interval(SWEEP_EVERY);
        tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        loop {
            tick.tick().await;
            match sweep_once(&st).await {
                Ok(0) => {}
                Ok(n) => tracing::info!(tried = n, "handover_reminders_tried"),
                Err(e) => tracing::warn!(code = e.code(), "handover_reminder_sweep_failed"),
            }
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_reminder_names_the_item_and_the_wait() {
        let first = reminder_text("HO-7", 125, false);
        assert!(
            first.starts_with("⏰ Overdue: nobody has answered this chat for ")
                && first.ends_with("(HO-7)."),
            "{first}"
        );
        assert!(!first.contains("last reminder"));
        assert!(reminder_text("HO-7", 400, true).ends_with("This is the last reminder."));
    }
}

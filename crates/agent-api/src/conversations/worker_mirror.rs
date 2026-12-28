//! Telegram worker topic mirror (issue #275 follow-up): once a handover has opened a Telegram forum topic, the
//! visitor's and the assistant's lines keep arriving there, like the legacy chat-bridge's `mirrorToGroup`
//! (`💬 <text>` for the visitor, `🤖 <text>` for the assistant; `staff` — typed in the topic itself —, `note`,
//! `system` and the platform's own notices are never mirrored).
//!
//! A `customer` or `agent` message stored while its conversation has an open handover item, on a job with a
//! verified, enabled Telegram worker binding, is queued in the message's own transaction ([`enqueue`], called from
//! `store::append_client`, savepoint-protected: a mirror-queue fault never aborts the message transaction). One
//! sweeper loop per replica drains the rest ([`spawn`], woken right after a queue by [`wake`] and ticking every
//! [`SWEEP_EVERY`] as a fallback) across tenants through `agent_claim_worker_mirror(limit, lease_secs)` (0312, the
//! 0206 claim shape). Every attempt holds a claim: a lease on `due_at` and a fresh `claim` token, taken in one
//! statement and committed before the edge is called, and every outcome is written only while the token is still
//! the row's — so two sweepers never post one line twice.
//!
//! The line goes through the edge's `/internal/worker-note` (the same route a helpdesk note takes; the edge routes
//! it by the binding's own kind), never `/internal/deliver`: the worker thread is the operator's, not the customer's.
//!
//! Outcomes: posted → `sent`; the item closed (`item_closed`), or no Telegram thread for it after [`THREAD_WAIT`]
//! (`no_thread`) or no binding (`no_binding`) → `skipped`; refused (`NoteError::Rejected`) or [`MAX_ATTEMPTS`] used
//! → `failed`; anything else is tried again after [`retry_after`]. A timeout after the request left (`NoteError::
//! Unknown`) is retried: the Telegram Bot API has no idempotency key and no way to read a topic back, so a line is
//! never dropped — the claim token keeps concurrent attempts from posting it twice, and only a timeout after Telegram
//! accepted the send can duplicate one. Message text is customer data: never in a log line or a metric label.
use std::collections::BTreeMap;
use std::sync::OnceLock;
use std::time::Duration;

use sqlx::{PgConnection, Row};
use tokio::sync::Notify;
use uuid::Uuid;

use super::edge_link::NoteError;
use super::{csat, handover, store};
use crate::error::ApiResult;
use crate::interaction::ConversationRef;
use crate::state::AppState;

/// How often the sweeper ticks when nothing woke it (the wake makes a fresh line land at once).
pub const SWEEP_EVERY: Duration = Duration::from_secs(10);
/// How long a claim holds a line: one edge call ([`super::edge_link::NOTE_TIMEOUT`]) plus the reads and writes
/// around it.
pub const LEASE: Duration = Duration::from_secs(120);
/// Waits after failed attempt 1, 2, …; [`MAX_ATTEMPTS`] is one more than its length.
pub const BACKOFF: [Duration; 4] = [
    Duration::from_secs(30),
    Duration::from_secs(120),
    Duration::from_secs(600),
    Duration::from_secs(1800),
];
/// Attempts per line before it is `failed` (`gave_up`).
pub const MAX_ATTEMPTS: i32 = 5;
/// How long a line written while its handover topic is still being opened waits for the thread before it is
/// `skipped`.
pub const THREAD_WAIT: Duration = Duration::from_secs(15 * 60);
/// How often such a line looks for its thread again (not counted as an attempt).
pub const THREAD_POLL: Duration = Duration::from_secs(30);
/// Rows one [`sweep_once`] claims at most (one claim call each).
pub const SWEEP_CAP: usize = 50;
/// How long [`spawn`] lets the queueing transaction commit before its wake-driven sweep.
const WAKE_DELAY: Duration = Duration::from_millis(100);

const _: () = assert!(MAX_ATTEMPTS as usize == BACKOFF.len() + 1);
const _: () = assert!(LEASE.as_secs() > super::edge_link::NOTE_TIMEOUT.as_secs() + 30);

fn secs(d: Duration) -> f64 {
    d.as_secs_f64()
}

/// The wait after `attempts` failed attempts; `None` once [`MAX_ATTEMPTS`] are used.
pub fn retry_after(attempts: i32) -> Option<Duration> {
    usize::try_from(attempts)
        .ok()?
        .checked_sub(1)
        .and_then(|i| BACKOFF.get(i))
        .copied()
}

/// Whether a stored message is mirrored into the worker topic: the visitor's and the assistant's own lines only.
/// A staff reply (typed in the topic itself), a note, a system line, and the platform's own handover notice / CSAT
/// prompt (stored as `agent` rows under their own authors) are not.
pub fn eligible(role: &str, author: &str) -> bool {
    match role.trim() {
        "customer" => true,
        "agent" => !matches!(author.trim(), handover::NOTICE_AUTHOR | csat::PROMPT_AUTHOR),
        _ => false,
    }
}

/// The line a message becomes in the topic: the legacy chat-bridge prefix (`💬` the visitor, `🤖` the assistant)
/// and the one-time download link redacted like the handover card. `None` for any other role or an empty text.
pub fn mirror_text(role: &str, text: &str) -> Option<String> {
    let prefix = match role.trim() {
        "customer" => "💬",
        "agent" => "🤖",
        _ => return None,
    };
    let text = text.trim();
    if text.is_empty() {
        return None;
    }
    Some(format!(
        "{prefix} {}",
        crate::channels::telegram_worker::redact_token_urls(text)
    ))
}

/// One stored chat line to consider for the Telegram worker mirror (a struct so the enqueue signature stays
/// within clippy's argument limit).
pub struct MirrorLine<'a> {
    pub job_id: Uuid,
    pub conversation_id: &'a str,
    pub message_id: Uuid,
    pub role: &'a str,
    pub author: &'a str,
    pub text: &'a str,
    pub at_ms: i64,
}

/// Queue `line` for the conversation's open handover item when the job has a verified, enabled Telegram worker
/// binding; otherwise nothing is queued (`false`). Runs in the message's own transaction, so a committed message is
/// never missing from the queue.
pub async fn enqueue(conn: &mut PgConnection, line: MirrorLine<'_>) -> ApiResult<bool> {
    let MirrorLine {
        job_id,
        conversation_id,
        message_id,
        role,
        author,
        text,
        at_ms,
    } = line;
    if !eligible(role, author) {
        return Ok(false);
    }
    let Some(body) = mirror_text(role, text) else {
        return Ok(false);
    };
    // the open handover item (a plain read: the message append never locks the queue row)
    let item: Option<String> = sqlx::query_scalar(
        "SELECT id FROM agent_handover_items \
          WHERE conversation_id = $1 AND state NOT IN ('resolved', 'returned_to_agent') \
          ORDER BY queued_at DESC LIMIT 1",
    )
    .bind(conversation_id)
    .fetch_optional(&mut *conn)
    .await?;
    let Some(item_id) = item else {
        return Ok(false);
    };
    let bound: bool = sqlx::query_scalar(
        "SELECT EXISTS (SELECT 1 FROM connector_bindings \
          WHERE job_id = $1 AND kind = 'telegram' AND side = 'worker' AND enabled AND verified_at IS NOT NULL)",
    )
    .bind(job_id)
    .fetch_one(&mut *conn)
    .await?;
    if !bound {
        return Ok(false);
    }
    let inserted = sqlx::query(
        "INSERT INTO conversation_worker_mirror \
            (tenant_id, job_id, conversation_id, message_id, item_id, role, body, at_ms) \
         VALUES (app_current_tenant(), $1, $2, $3, $4, $5, $6, $7) \
         ON CONFLICT (message_id) DO NOTHING",
    )
    .bind(job_id)
    .bind(conversation_id)
    .bind(message_id)
    .bind(&item_id)
    .bind(role.trim())
    .bind(&body)
    .bind(at_ms)
    .execute(&mut *conn)
    .await?;
    Ok(inserted.rows_affected() > 0)
}

/// Wake the sweeper: a line was just queued (inside its transaction, so [`spawn`] settles briefly before sweeping).
pub fn wake() {
    WAKE.get_or_init(Notify::new).notify_one();
}

static WAKE: OnceLock<Notify> = OnceLock::new();

#[derive(sqlx::FromRow)]
struct Claimed {
    tenant_id: Uuid,
    job_id: Uuid,
    conversation_id: String,
    message_id: Uuid,
    claim: Uuid,
    attempts: i32,
}

/// Claim one due line of any tenant (a [`LEASE`] from now), or `None` when nothing is due.
async fn claim_one(st: &AppState) -> ApiResult<Option<Claimed>> {
    let row: Option<Claimed> = sqlx::query_as(
        "SELECT tenant_id, job_id, conversation_id, message_id, claim, attempts \
           FROM agent_claim_worker_mirror($1, $2)",
    )
    .bind(1_i32)
    .bind(i32::try_from(LEASE.as_secs()).unwrap_or(i32::MAX))
    .fetch_optional(&st.db)
    .await?;
    Ok(row)
}

/// Claim due lines of every tenant one at a time, up to [`SWEEP_CAP`], trying each before claiming the next; how
/// many were tried. A database error of the claim is returned; one line's failure is logged and the rest go on.
pub async fn sweep_once(st: &AppState) -> ApiResult<usize> {
    let mut tried = 0;
    for _ in 0..SWEEP_CAP {
        let Some(row) = claim_one(st).await? else {
            break;
        };
        attempt(st, &row).await;
        tried += 1;
    }
    Ok(tried)
}

/// One attempt of a claimed line; its failure is logged (the row keeps its lease and is claimed again after it).
async fn attempt(st: &AppState, row: &Claimed) {
    match mirror_one(st, row).await {
        Ok(outcome) => {
            metrics::counter!("agent_worker_mirror_total", "outcome" => outcome).increment(1);
        }
        Err(e) => tracing::warn!(
            tenant = %row.tenant_id,
            conversation = %row.conversation_id,
            code = e.code(),
            attempts = row.attempts,
            "worker_mirror_failed"
        ),
    }
}

/// Where a claimed line goes: the topic thread and the binding that opened it, or why it goes nowhere.
enum Target {
    Send {
        thread: ConversationRef,
        binding: Uuid,
        body: String,
    },
    /// No thread yet, and the line is still within [`THREAD_WAIT`].
    Wait,
    Skip(&'static str),
    /// The claim is no longer this attempt's (another attempt finished it, or re-claimed it after the lease).
    Lost,
}

/// Try claimed line `row` once; the outcome's metric label.
async fn mirror_one(st: &AppState, row: &Claimed) -> ApiResult<&'static str> {
    let mut tx = store::begin_job(&st.db, row.tenant_id, row.job_id).await?;
    let target = target(&mut tx, row).await?;
    let (thread, binding, body) = match target {
        Target::Lost => {
            tx.commit().await?;
            return Ok("lost");
        }
        Target::Wait => {
            // looking for the thread is not an attempt
            sqlx::query(
                "UPDATE conversation_worker_mirror \
                    SET due_at = now() + make_interval(secs => $3), claim = NULL, \
                        attempts = GREATEST(attempts - 1, 0) \
                  WHERE message_id = $1 AND claim = $2",
            )
            .bind(row.message_id)
            .bind(row.claim)
            .bind(secs(THREAD_POLL))
            .execute(&mut *tx)
            .await?;
            tx.commit().await?;
            return Ok("waiting_for_thread");
        }
        Target::Skip(why) => {
            finish(&mut tx, row, "skipped", Some(why)).await?;
            tx.commit().await?;
            return Ok("skipped");
        }
        Target::Send {
            thread,
            binding,
            body,
        } => (thread, binding, body),
    };
    tx.commit().await?;
    let Some(edge) = st.edge.clone() else {
        // queued while the edge was configured: kept for a replica that has it
        let mut tx = store::begin_job(&st.db, row.tenant_id, row.job_id).await?;
        reschedule(&mut tx, row, "edge_not_configured").await?;
        tx.commit().await?;
        return Ok("retry");
    };
    let sent = edge
        .worker_note(row.tenant_id, row.job_id, &thread, binding, &body, false)
        .await;
    let mut tx = store::begin_job(&st.db, row.tenant_id, row.job_id).await?;
    let outcome = match sent {
        Ok(()) => {
            finish(&mut tx, row, "sent", None).await?;
            "sent"
        }
        Err(NoteError::Rejected(code)) => {
            finish(&mut tx, row, "failed", Some(code)).await?;
            "failed"
        }
        Err(NoteError::Unknown) => reschedule(&mut tx, row, "delivery_unknown").await?,
        Err(NoteError::Retry(code)) => reschedule(&mut tx, row, code).await?,
    };
    tx.commit().await?;
    Ok(outcome)
}

/// The claimed line's target, read under its claim.
async fn target(conn: &mut PgConnection, row: &Claimed) -> ApiResult<Target> {
    let Some(m) = sqlx::query(
        "SELECT body, at_ms, item_id FROM conversation_worker_mirror \
          WHERE message_id = $1 AND claim = $2 AND state = 'pending'",
    )
    .bind(row.message_id)
    .bind(row.claim)
    .fetch_optional(&mut *conn)
    .await?
    else {
        return Ok(Target::Lost);
    };
    let body: String = m.get("body");
    let at_ms: i64 = m.get("at_ms");
    let item_id: String = m.get("item_id");
    // a resolved or returned handover stops the mirror: the topic is no longer live
    let state: Option<String> =
        sqlx::query_scalar("SELECT state FROM agent_handover_items WHERE id = $1")
            .bind(&item_id)
            .fetch_optional(&mut *conn)
            .await?;
    match state.as_deref() {
        Some("resolved" | "returned_to_agent") => return Ok(Target::Skip("item_closed")),
        Some(_) => {}
        None => return Ok(Target::Skip("no_item")),
    }
    // the Telegram thread the handover opened for this item
    let r = sqlx::query(
        "SELECT external_id, route FROM channel_conversation_refs \
          WHERE conversation_id = $1 AND item_id = $2 AND side = 'worker' AND channel = 'telegram' \
          ORDER BY updated_at DESC LIMIT 1",
    )
    .bind(&row.conversation_id)
    .bind(&item_id)
    .fetch_optional(&mut *conn)
    .await?;
    let Some(r) = r else {
        let waited = super::now_ms().saturating_sub(at_ms);
        let wait_ms = i64::try_from(THREAD_WAIT.as_millis()).unwrap_or(i64::MAX);
        return Ok(if waited < wait_ms {
            Target::Wait
        } else {
            Target::Skip("no_thread")
        });
    };
    let thread_id: String = r.get("external_id");
    let route: BTreeMap<String, String> =
        serde_json::from_value(r.get::<serde_json::Value, _>("route")).unwrap_or_default();
    // the binding that opened the topic; a ref stored before the route carried it: the job's telegram worker binding
    let binding = match route.get("binding_id").and_then(|b| Uuid::parse_str(b).ok()) {
        Some(b) => Some(b),
        None => {
            sqlx::query_scalar(
                "SELECT id FROM connector_bindings \
                  WHERE job_id = $1 AND kind = 'telegram' AND side = 'worker' AND enabled AND verified_at IS NOT NULL \
                  ORDER BY created_at LIMIT 1",
            )
            .bind(row.job_id)
            .fetch_optional(&mut *conn)
            .await?
        }
    };
    let Some(binding) = binding else {
        return Ok(Target::Skip("no_binding"));
    };
    Ok(Target::Send {
        thread: ConversationRef {
            channel: "telegram".into(),
            id: thread_id,
            route,
        },
        binding,
        body,
    })
}

/// End the claimed line in `state` (`sent`, `skipped` or `failed`).
async fn finish(
    conn: &mut PgConnection,
    row: &Claimed,
    state: &'static str,
    error: Option<&str>,
) -> ApiResult<()> {
    sqlx::query(
        "UPDATE conversation_worker_mirror \
            SET state = $3, due_at = NULL, claim = NULL, last_error = $4, \
                sent_at = CASE WHEN $3 = 'sent' THEN now() END \
          WHERE message_id = $1 AND claim = $2",
    )
    .bind(row.message_id)
    .bind(row.claim)
    .bind(state)
    .bind(error)
    .execute(conn)
    .await?;
    Ok(())
}

/// Try the claimed line again after [`retry_after`], or end it `failed` (`gave_up`) once [`MAX_ATTEMPTS`] are used;
/// the metric label.
async fn reschedule(
    conn: &mut PgConnection,
    row: &Claimed,
    error: &'static str,
) -> ApiResult<&'static str> {
    let Some(wait) = retry_after(row.attempts) else {
        tracing::warn!(
            tenant = %row.tenant_id,
            conversation = %row.conversation_id,
            attempts = row.attempts,
            "worker_mirror_given_up"
        );
        finish(conn, row, "failed", Some("gave_up")).await?;
        return Ok("failed");
    };
    sqlx::query(
        "UPDATE conversation_worker_mirror \
            SET due_at = now() + make_interval(secs => $3), claim = NULL, last_error = $4 \
          WHERE message_id = $1 AND claim = $2",
    )
    .bind(row.message_id)
    .bind(row.claim)
    .bind(secs(wait))
    .bind(error)
    .execute(conn)
    .await?;
    Ok("retry")
}

/// Start the sweeper: [`sweep_once`] on every [`SWEEP_EVERY`] tick, and right after a queued line wakes it.
pub fn spawn(st: AppState) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        let notify = WAKE.get_or_init(Notify::new);
        let mut tick = tokio::time::interval(SWEEP_EVERY);
        tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        loop {
            tokio::select! {
                _ = tick.tick() => {}
                _ = notify.notified() => {
                    // the line is queued inside the message's transaction: let it commit first
                    tokio::time::sleep(WAKE_DELAY).await;
                }
            }
            match sweep_once(&st).await {
                Ok(0) => {}
                Ok(n) => tracing::info!(tried = n, "worker_mirrors_tried"),
                Err(e) => tracing::warn!(code = e.code(), "worker_mirror_sweep_failed"),
            }
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn five_attempts_with_growing_waits() {
        assert_eq!(retry_after(0), None);
        assert_eq!(retry_after(1), Some(Duration::from_secs(30)));
        assert_eq!(retry_after(2), Some(Duration::from_secs(120)));
        assert_eq!(retry_after(4), Some(Duration::from_secs(1800)));
        assert_eq!(retry_after(MAX_ATTEMPTS), None);
        assert_eq!(retry_after(9), None);
    }

    #[test]
    fn the_mirror_line_carries_the_legacy_prefix() {
        assert_eq!(
            mirror_text("customer", "  hi there  ").as_deref(),
            Some("💬 hi there")
        );
        assert_eq!(
            mirror_text("agent", "How can I help?").as_deref(),
            Some("🤖 How can I help?")
        );
        // never the roles that did not come from the visitor or the assistant
        for role in ["staff", "note", "system", "caller", ""] {
            assert_eq!(mirror_text(role, "x"), None, "{role}");
        }
        // an empty line is nothing to post
        for text in ["", "   ", "\n\t"] {
            assert_eq!(mirror_text("customer", text), None, "{text:?}");
        }
    }

    #[test]
    fn the_mirror_line_redacts_one_time_download_links() {
        assert_eq!(
            mirror_text(
                "customer",
                "my book: https://nonagentic.ai/book/download?token=secret99 thanks"
            )
            .as_deref(),
            Some("💬 my book: [download link shown in the chat] thanks")
        );
        // a link without a token stays; the assistant's own line is redacted too
        assert_eq!(
            mirror_text("agent", "see https://maps.google.com/?q=1,2").as_deref(),
            Some("🤖 see https://maps.google.com/?q=1,2")
        );
        assert_eq!(
            mirror_text("agent", "https://a.test/x?x=1&token=abc").as_deref(),
            Some("🤖 [download link shown in the chat]")
        );
    }

    #[test]
    fn only_the_visitors_and_the_assistants_own_lines_are_eligible() {
        assert!(eligible("customer", "Femke"));
        assert!(eligible("agent", "agent"));
        assert!(eligible("agent", "mcp_task"));
        // the operator typed a staff message in the topic itself
        assert!(!eligible("staff", "anna@alpha.example"));
        assert!(!eligible("note", "u-agent"));
        assert!(!eligible("system", "owner"));
        // the platform's own notices are stored as agent rows under their own authors
        assert!(!eligible("agent", handover::NOTICE_AUTHOR));
        assert!(!eligible("agent", csat::PROMPT_AUTHOR));
    }
}

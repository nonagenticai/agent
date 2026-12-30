//! Telegram worker topic mirror (issue #275 follow-up, crate::conversations::worker_mirror): after a handover opened
//! a Telegram topic, the visitor's and the assistant's lines are queued in the message's own transaction and posted
//! into the topic through the edge's `/internal/worker-note`; a staff reply, a note, a system line and the platform's
//! notices are not; a resolved handover stops the mirror; the outbox retries with backoff and never posts a line
//! twice. Real Postgres 19.
use crate::common;

use agent_api::conversations::{csat, handover, store, worker_mirror};
use axum::http::StatusCode;
use common::conv::{self, Ctx};
use serde_json::json;
use uuid::Uuid;

const BOT_TOKEN: &str = "123456789:test-not-a-real-bot-token-000000";
const WEBHOOK_SECRET: &str = "test-webhook-secret-0001";
const CHAT_ID: i64 = -1004368404922;

/// A verified Telegram worker binding on j1: a handover opens a topic in its supergroup (`thread-{item}` from the
/// fake edge) and the mirror posts the visitor's and the assistant's lines into it.
pub(crate) async fn telegram_worker(c: &Ctx) -> Uuid {
    let (s, b) = c
        .call(
            "POST",
            "/api/jobs/j1/channel-bindings",
            "u-int",
            json!({
                "kind": "telegram", "side": "worker", "label": "Staff topics",
                "settings": {"chat_id": CHAT_ID, "staff": {"7619636015": "agent@alpha.example"}},
                "credential": {"bot_token": BOT_TOKEN, "webhook_secret": WEBHOOK_SECRET},
            }),
        )
        .await;
    assert_eq!(s, StatusCode::CREATED, "{b}");
    c.verify_all().await;
    b["id"].as_str().unwrap().parse().unwrap()
}

/// A conversation on web chat `wc` whose customer asked for a person: (conversation id, item id).
pub(crate) async fn queued(c: &Ctx, wc: &str) -> (String, String) {
    let (s, b) = c
        .inbound(wc, &format!("{wc}-1"), "Can I speak to a real person?")
        .await;
    assert_eq!(s, StatusCode::OK, "{b}");
    assert_eq!(b["status"], "queued", "{b}");
    (
        b["conversation_id"].as_str().unwrap().to_string(),
        b["item_id"].as_str().unwrap().to_string(),
    )
}

/// Wait until the handover's Telegram worker thread ref is stored (the notify runs off the inbound request).
pub(crate) async fn wait_telegram_thread(c: &Ctx) {
    for _ in 0..common::DETACHED_POLLS {
        if !c
            .texts("SELECT external_id FROM channel_conversation_refs WHERE side = 'worker' AND channel = 'telegram'")
            .await
            .is_empty()
        {
            return;
        }
        tokio::time::sleep(std::time::Duration::from_millis(25)).await;
    }
    panic!("no Telegram worker thread was stored");
}

/// Store one message in `conv_id` through the app's own append path (role/author as given).
async fn append(c: &Ctx, conv_id: &str, role: &str, author: &str, text: &str) -> Uuid {
    let mut tx = store::begin_job(&c.e.state.db, c.t, c.job).await.unwrap();
    let s = store::append(
        &mut tx,
        store::NewMessage {
            job_id: c.job,
            conversation_id: conv_id,
            role,
            author,
            text,
            case_id: None,
            external_id: None,
        },
    )
    .await
    .unwrap()
    .expect("stored");
    tx.commit().await.unwrap();
    s.message_id
}

#[derive(sqlx::FromRow)]
struct MirrorRow {
    state: Option<String>,
    attempts: i32,
    last_error: Option<String>,
    body: Option<String>,
    claim: Option<Uuid>,
}

async fn mirror_row(c: &Ctx, message_id: Uuid) -> Option<MirrorRow> {
    sqlx::query_as(
        "SELECT state, attempts, last_error, body, claim FROM conversation_worker_mirror \
          WHERE message_id = $1",
    )
    .bind(message_id)
    .fetch_optional(&c.e.owner)
    .await
    .unwrap()
}

/// Make a pending line due now (the owner pool bypasses RLS).
async fn force_due(c: &Ctx, message_id: Uuid) {
    sqlx::query(
        "UPDATE conversation_worker_mirror SET due_at = now() WHERE message_id = $1 AND state = 'pending'",
    )
    .bind(message_id)
    .execute(&c.e.owner)
    .await
    .unwrap();
}

#[tokio::test]
async fn a_visitor_message_after_the_handover_is_mirrored_into_the_telegram_topic() {
    let c = conv::setup().await;
    let tg = telegram_worker(&c).await;
    let (_conv_id, item) = queued(&c, "wc-1").await;
    wait_telegram_thread(&c).await;
    // the first visitor message that queued the handover is in the card's transcript, not mirrored
    assert_eq!(
        c.texts("SELECT state FROM conversation_worker_mirror")
            .await
            .len(),
        0,
        "nothing queued yet"
    );
    // the next visitor message is stored and queued in its own transaction
    let (s, b) = c.inbound("wc-1", "wc-1-2", "  hi there  ").await;
    assert_eq!(s, StatusCode::OK, "{b}");
    assert_eq!(b["status"], "queued", "{b}");
    let id: Uuid = sqlx::query_scalar(
        "SELECT message_id FROM conversation_message WHERE external_id = 'wc-1-2'",
    )
    .fetch_one(&c.e.owner)
    .await
    .unwrap();
    let row = mirror_row(&c, id).await.expect("queued for the mirror");
    assert_eq!(row.state.as_deref(), Some("pending"));
    assert_eq!(
        row.body.as_deref(),
        Some("💬 hi there"),
        "legacy prefix, trimmed"
    );
    assert_eq!(row.attempts, 0);
    // one sweep posts it into the topic through the edge's /internal/worker-note
    assert_eq!(worker_mirror::sweep_once(&c.e.state).await.unwrap(), 1);
    let n = c.edge.notes();
    assert_eq!(n.len(), 1, "{n:?}");
    assert_eq!(n[0]["thread"]["channel"], "telegram");
    assert_eq!(n[0]["thread"]["id"], format!("thread-{item}"));
    assert_eq!(n[0]["binding_id"], tg.to_string());
    assert_eq!(n[0]["check_first"], false, "{n:?}");
    assert_eq!(n[0]["text"], "💬 hi there");
    assert!(
        c.edge.delivered().is_empty(),
        "the mirror never reaches the customer's channel: {:?}",
        c.edge.delivered()
    );
    let row = mirror_row(&c, id).await.unwrap();
    assert_eq!(row.state.as_deref(), Some("sent"));
    assert_eq!(row.attempts, 1);
    assert_eq!(row.last_error, None);
    assert_eq!(row.claim, None);
    let sent_at: Option<chrono::DateTime<chrono::Utc>> =
        sqlx::query_scalar("SELECT sent_at FROM conversation_worker_mirror WHERE message_id = $1")
            .bind(id)
            .fetch_one(&c.e.owner)
            .await
            .unwrap();
    assert!(sent_at.is_some(), "sent_at stamped");
    // a second sweep posts nothing more
    assert_eq!(worker_mirror::sweep_once(&c.e.state).await.unwrap(), 0);
    assert_eq!(c.edge.notes().len(), 1);
    // and the conversation still reads as the customer's own transcript
    assert!(
        c.texts("SELECT text FROM conversation_message WHERE role = 'customer' ORDER BY at_ms")
            .await
            .iter()
            .any(|t| t == "hi there")
    );
}

#[tokio::test]
async fn the_assistants_reply_is_mirrored_and_other_roles_and_platform_notices_are_not() {
    let c = conv::setup().await;
    let _tg = telegram_worker(&c).await;
    let (conv_id, _item) = queued(&c, "wc-1").await;
    wait_telegram_thread(&c).await;

    // the assistant's own reply: 🤖 with the text
    let reply = append(
        &c,
        &conv_id,
        "agent",
        "agent",
        "Hello! Here is the link: https://nonagentic.ai/book/download?token=secret99",
    )
    .await;
    assert!(
        mirror_row(&c, reply).await.is_some(),
        "the assistant's reply is queued"
    );
    assert_eq!(
        mirror_row(&c, reply).await.unwrap().body.as_deref(),
        Some("🤖 Hello! Here is the link: [download link shown in the chat]")
    );
    worker_mirror::sweep_once(&c.e.state).await.unwrap();
    let n = c.edge.notes();
    assert_eq!(n.len(), 1, "{n:?}");
    assert_eq!(
        n[0]["text"],
        "🤖 Hello! Here is the link: [download link shown in the chat]"
    );
    assert!(!n[0]["text"].as_str().unwrap().contains("secret99"));

    // the operator typed a staff reply in the topic itself: never mirrored back
    let staff = append(
        &c,
        &conv_id,
        "staff",
        "agent@alpha.example",
        "I'll take this one.",
    )
    .await;
    assert!(
        mirror_row(&c, staff).await.is_none(),
        "a staff reply is not mirrored"
    );
    // a note, a system line, and the platform's own agent notices: not mirrored
    let note = append(&c, &conv_id, "note", "u-agent", "check the VAT number").await;
    assert!(
        mirror_row(&c, note).await.is_none(),
        "a note is not mirrored"
    );
    let sys = append(
        &c,
        &conv_id,
        "system",
        "owner",
        "Anna took this conversation",
    )
    .await;
    assert!(
        mirror_row(&c, sys).await.is_none(),
        "a system line is not mirrored"
    );
    let notice = append(
        &c,
        &conv_id,
        "agent",
        handover::NOTICE_AUTHOR,
        "I've passed this conversation to a colleague.",
    )
    .await;
    assert!(
        mirror_row(&c, notice).await.is_none(),
        "the handover notice is not mirrored"
    );
    let prompt = append(
        &c,
        &conv_id,
        "agent",
        csat::PROMPT_AUTHOR,
        "How was the help you received?",
    )
    .await;
    assert!(
        mirror_row(&c, prompt).await.is_none(),
        "the CSAT prompt is not mirrored"
    );

    // the next sweep posts nothing more
    assert_eq!(worker_mirror::sweep_once(&c.e.state).await.unwrap(), 0);
    assert_eq!(c.edge.notes().len(), 1);
}

#[tokio::test]
async fn no_mirror_without_an_open_item_or_a_telegram_worker_binding() {
    // a Telegram worker binding, but no handover item: a plain conversation is not mirrored
    let c = conv::setup().await;
    let _tg = telegram_worker(&c).await;
    let (conv_id, _case) = c.customer_case("wc-1", "wc-1-1", "Hello").await;
    let id = append(&c, &conv_id, "customer", "Femke", "just chatting").await;
    assert!(
        mirror_row(&c, id).await.is_none(),
        "no open item: not queued"
    );

    // an open item, but only a helpdesk worker binding (no Telegram worker): not queued
    let c2 = conv::setup().await;
    let (s, b) = c2
        .call(
            "POST",
            "/api/jobs/j1/channel-bindings",
            "u-int",
            json!({"kind": "helpdesk", "side": "worker", "external_id": "helpdesk.test#support",
                   "label": "Ops",
                   "settings": {"base_url": "https://helpdesk.example", "service_user": "bot@helpdesk.example"},
                   "credential": {"api_key": "key-test", "api_secret": "secret-test",
                                  "webhook_secret": "wh-secret-test-0123456789"}}),
        )
        .await;
    assert_eq!(s, StatusCode::CREATED, "{b}");
    c2.verify_all().await;
    let (conv2, _item) = queued(&c2, "wc-1").await;
    let id2 = append(&c2, &conv2, "customer", "Femke", "still here").await;
    assert!(
        mirror_row(&c2, id2).await.is_none(),
        "no Telegram worker binding: not queued"
    );
    assert_eq!(worker_mirror::sweep_once(&c2.e.state).await.unwrap(), 0);
    assert!(c2.edge.notes().is_empty());
}

#[tokio::test]
async fn a_resolved_handover_stops_the_mirror() {
    let c = conv::setup().await;
    let _tg = telegram_worker(&c).await;
    let (conv_id, item) = queued(&c, "wc-1").await;
    wait_telegram_thread(&c).await;

    // a line queued while the item is open, then the item is resolved before the sweep: nothing is posted
    let before = append(&c, &conv_id, "customer", "Femke", "one more thing").await;
    assert!(mirror_row(&c, before).await.is_some());
    sqlx::query(
        "UPDATE agent_handover_items SET state = 'resolved', closed_at = now(), closed_by = 'u-agent' \
          WHERE id = $1",
    )
    .bind(&item)
    .execute(&c.e.owner)
    .await
    .unwrap();
    assert_eq!(worker_mirror::sweep_once(&c.e.state).await.unwrap(), 1);
    let row = mirror_row(&c, before).await.unwrap();
    assert_eq!(row.state.as_deref(), Some("skipped"));
    assert_eq!(row.last_error.as_deref(), Some("item_closed"));
    assert!(c.edge.notes().is_empty(), "{:?}", c.edge.notes());

    // a message stored after the resolve is not queued at all
    let after = append(&c, &conv_id, "customer", "Femke", "thanks, bye").await;
    assert!(mirror_row(&c, after).await.is_none());
}

#[tokio::test]
async fn a_line_waits_for_the_thread_then_skips_after_the_wait() {
    let c = conv::setup().await;
    let _tg = telegram_worker(&c).await;
    let (conv_id, _item) = queued(&c, "wc-1").await;
    wait_telegram_thread(&c).await;
    // the topic was never opened (the worker ref is gone): the line waits, not counted as an attempt
    sqlx::query(
        "DELETE FROM channel_conversation_refs WHERE side = 'worker' AND channel = 'telegram'",
    )
    .execute(&c.e.owner)
    .await
    .unwrap();
    let id = append(&c, &conv_id, "customer", "Femke", "anyone there?").await;
    assert_eq!(worker_mirror::sweep_once(&c.e.state).await.unwrap(), 1);
    let row = mirror_row(&c, id).await.unwrap();
    assert_eq!(row.state.as_deref(), Some("pending"));
    assert_eq!(row.attempts, 0, "looking for the thread is not an attempt");
    assert_eq!(row.claim, None);
    let due_in: bool = sqlx::query_scalar(
        "SELECT due_at > now() + interval '5 seconds' FROM conversation_worker_mirror WHERE message_id = $1",
    )
    .bind(id)
    .fetch_one(&c.e.owner)
    .await
    .unwrap();
    assert!(due_in, "re-checked after THREAD_POLL");
    assert!(c.edge.notes().is_empty());

    // past THREAD_WAIT (15 min after the message): nothing to mirror to, so it is skipped
    sqlx::query("UPDATE conversation_worker_mirror SET at_ms = at_ms - 16 * 60 * 1000 WHERE message_id = $1")
        .bind(id)
        .execute(&c.e.owner)
        .await
        .unwrap();
    force_due(&c, id).await;
    assert_eq!(worker_mirror::sweep_once(&c.e.state).await.unwrap(), 1);
    let row = mirror_row(&c, id).await.unwrap();
    assert_eq!(row.state.as_deref(), Some("skipped"));
    assert_eq!(row.last_error.as_deref(), Some("no_thread"));
    assert!(c.edge.notes().is_empty());
}

#[tokio::test]
async fn a_failed_post_retries_with_backoff_until_sent() {
    let c = conv::setup().await;
    let _tg = telegram_worker(&c).await;
    let (conv_id, _item) = queued(&c, "wc-1").await;
    wait_telegram_thread(&c).await;
    c.edge.note_answers(&[502]);
    let id = append(&c, &conv_id, "customer", "Femke", "hello again").await;
    assert_eq!(worker_mirror::sweep_once(&c.e.state).await.unwrap(), 1);
    let row = mirror_row(&c, id).await.unwrap();
    assert_eq!(row.state.as_deref(), Some("pending"));
    assert_eq!(row.attempts, 1);
    assert_eq!(row.last_error.as_deref(), Some("delivery_failed"));
    assert_eq!(row.claim, None);
    let waiting: bool = sqlx::query_scalar(
        "SELECT due_at > now() + interval '5 seconds' FROM conversation_worker_mirror WHERE message_id = $1",
    )
    .bind(id)
    .fetch_one(&c.e.owner)
    .await
    .unwrap();
    assert!(waiting, "rescheduled with backoff");
    assert_eq!(c.edge.notes().len(), 1);

    // the edge is back: the next sweep posts it, once, with the same text
    force_due(&c, id).await;
    assert_eq!(worker_mirror::sweep_once(&c.e.state).await.unwrap(), 1);
    let n = c.edge.notes();
    assert_eq!(n.len(), 2, "{n:?}");
    assert_eq!(n[0]["text"], n[1]["text"]);
    assert_eq!(n[1]["text"], "💬 hello again");
    let row = mirror_row(&c, id).await.unwrap();
    assert_eq!(row.state.as_deref(), Some("sent"));
    assert_eq!(row.attempts, 2);
    assert_eq!(row.last_error, None, "a sent line carries no error");
}

#[tokio::test]
async fn a_rejected_line_is_failed_and_not_retried() {
    let c = conv::setup().await;
    let _tg = telegram_worker(&c).await;
    let (conv_id, _item) = queued(&c, "wc-1").await;
    wait_telegram_thread(&c).await;
    c.edge.note_answers(&[422]);
    let id = append(&c, &conv_id, "customer", "Femke", "too long for the topic").await;
    assert_eq!(worker_mirror::sweep_once(&c.e.state).await.unwrap(), 1);
    let row = mirror_row(&c, id).await.unwrap();
    assert_eq!(row.state.as_deref(), Some("failed"));
    assert_eq!(row.attempts, 1);
    assert_eq!(row.last_error.as_deref(), Some("delivery_rejected"));
    // failed is final: a sweep sends nothing more
    assert_eq!(worker_mirror::sweep_once(&c.e.state).await.unwrap(), 0);
    assert_eq!(c.edge.notes().len(), 1);
}

#[tokio::test]
async fn an_exhausted_line_is_failed_gave_up() {
    let c = conv::setup().await;
    let _tg = telegram_worker(&c).await;
    let (conv_id, _item) = queued(&c, "wc-1").await;
    wait_telegram_thread(&c).await;
    c.edge.note_answers(&[502]);
    let id = append(&c, &conv_id, "customer", "Femke", "last chance").await;
    assert_eq!(worker_mirror::sweep_once(&c.e.state).await.unwrap(), 1);
    sqlx::query("UPDATE conversation_worker_mirror SET attempts = 4 WHERE message_id = $1")
        .bind(id)
        .execute(&c.e.owner)
        .await
        .unwrap();
    c.edge.note_answers(&[502]);
    force_due(&c, id).await;
    assert_eq!(worker_mirror::sweep_once(&c.e.state).await.unwrap(), 1);
    let row = mirror_row(&c, id).await.unwrap();
    assert_eq!(row.state.as_deref(), Some("failed"));
    assert_eq!(row.attempts, 5);
    assert_eq!(row.last_error.as_deref(), Some("gave_up"));
}

#[tokio::test]
async fn two_sweeps_never_post_one_line_twice() {
    let c = conv::setup().await;
    let _tg = telegram_worker(&c).await;
    let (conv_id, _item) = queued(&c, "wc-1").await;
    wait_telegram_thread(&c).await;
    c.edge.note_answers(&[502]);
    let id = append(&c, &conv_id, "customer", "Femke", "once only").await;
    assert_eq!(worker_mirror::sweep_once(&c.e.state).await.unwrap(), 1);
    assert_eq!(c.edge.notes().len(), 1);
    force_due(&c, id).await;
    let (a, b) = tokio::join!(
        worker_mirror::sweep_once(&c.e.state),
        worker_mirror::sweep_once(&c.e.state)
    );
    let (a, b) = (a.unwrap(), b.unwrap());
    assert_eq!(
        a + b,
        1,
        "one sweep claimed the line, the other nothing: {a} {b}"
    );
    let n = c.edge.notes();
    assert_eq!(n.len(), 2, "{n:?}");
    let row = mirror_row(&c, id).await.unwrap();
    assert_eq!(row.state.as_deref(), Some("sent"));
    assert_eq!(row.attempts, 2);
}

//! Overdue handover reminders (#314, crate::conversations::overdue): staff read one line in the handover's Telegram
//! topic when nobody answered in time, one more later, never a third; none for an item that was answered, closed, of a
//! demo tenant or of the test environment; one that falls due while closed waits for the opening. Real Postgres 19.
use crate::common;
use crate::worker_mirror::{queued, telegram_worker, wait_telegram_thread};

use agent_api::conversations::overdue;
use common::conv::{self, Ctx};
use serde_json::{Value, json};

/// A verified Telegram worker binding on j1 and one production item whose topic is open: the item id.
async fn handed_over(c: &Ctx) -> String {
    telegram_worker(c).await;
    let (_, item) = queued(c, "wc-1").await;
    wait_telegram_thread(c).await;
    set(
        c,
        "env = 'prod', first_response_due = now() + interval '1 hour'",
    )
    .await;
    item
}

/// Change the tenant's only item (owner pool).
async fn set(c: &Ctx, what: &str) {
    sqlx::query(sqlx::AssertSqlSafe(format!(
        "UPDATE agent_handover_items SET {what} WHERE tenant_id = '{}'",
        c.t
    )))
    .execute(&c.e.owner)
    .await
    .unwrap();
}

const OVERDUE: &str =
    "queued_at = now() - interval '3 hours', first_response_due = now() - interval '1 minute'";
const DUE_NOW: &str = "reminder_due_at = now() - interval '1 second'";

async fn item(c: &Ctx) -> Value {
    sqlx::query_scalar("SELECT to_jsonb(h) FROM agent_handover_items h WHERE tenant_id = $1")
        .bind(c.t)
        .fetch_one(&c.e.owner)
        .await
        .unwrap()
}

async fn sweep(c: &Ctx) {
    overdue::sweep_once(&c.e.state).await.unwrap();
}

/// CHAT-OVERDUE-1 / CHAT-OVERDUE-2: one reminder in the item's topic, one repeat, never a third.
#[tokio::test]
async fn an_overdue_handover_is_reminded_once_and_repeated_once() {
    let c = conv::setup().await;
    let id = handed_over(&c).await;
    sweep(&c).await;
    assert!(c.edge.notes().is_empty(), "not due yet");

    set(&c, OVERDUE).await;
    sweep(&c).await;
    sweep(&c).await;
    let n = c.edge.notes();
    assert_eq!(n.len(), 1, "one reminder, not one per sweep: {n:?}");
    assert_eq!(n[0]["thread"]["id"], format!("thread-{id}"));
    let text = n[0]["text"].as_str().unwrap();
    assert!(text.contains("Overdue") && text.contains(&id), "{text}");
    assert!(!text.contains("real person"), "no customer text: {text}");
    let first = item(&c).await;
    assert_eq!(first["reminders_sent"], 1);
    assert_eq!(first["reminder_state"], "pending");
    assert!(first["overdue_at"].is_string(), "{first}");

    set(&c, DUE_NOW).await;
    sweep(&c).await;
    let n = c.edge.notes();
    assert_eq!(n.len(), 2, "{n:?}");
    assert!(n[1]["text"].as_str().unwrap().contains("last reminder"));
    let second = item(&c).await;
    assert_eq!(second["reminder_state"], "done");
    assert_eq!(second["overdue_at"], first["overdue_at"], "stamped once");

    set(&c, DUE_NOW).await;
    sweep(&c).await;
    assert_eq!(c.edge.notes().len(), 2, "never a third");
    assert!(
        c.edge.delivered().is_empty(),
        "the customer reads none of it"
    );
}

/// CHAT-OVERDUE-3: nothing for an answered or closed item, the test environment or a demo tenant.
#[tokio::test]
async fn an_item_nobody_waits_for_is_not_reminded() {
    let c = conv::setup().await;
    handed_over(&c).await;
    set(&c, OVERDUE).await;
    for (off, on) in [
        ("first_response_at = now()", "first_response_at = NULL"),
        (
            "state = 'resolved', closed_at = now()",
            "state = 'queued', closed_at = NULL",
        ),
        ("env = 'test'", "env = 'prod'"),
    ] {
        set(&c, off).await;
        sweep(&c).await;
        assert!(c.edge.notes().is_empty(), "{off}");
        assert_eq!(item(&c).await["overdue_at"], Value::Null, "{off}");
        set(&c, on).await;
    }
    demo(&c, true).await;
    sweep(&c).await;
    assert!(c.edge.notes().is_empty(), "a demo tenant");
    demo(&c, false).await;
    sweep(&c).await;
    assert_eq!(c.edge.notes().len(), 1, "the same item, once it counts");
}

async fn demo(c: &Ctx, on: bool) {
    sqlx::query(
        "UPDATE tenants SET demo = $2, demo_set_by = 'test', demo_set_at = now() WHERE id = $1",
    )
    .bind(c.t)
    .bind(on)
    .execute(&c.e.owner)
    .await
    .unwrap();
}

/// CHAT-OVERDUE-1: an item that falls due while the job is closed waits for the opening and is not overdue yet.
#[tokio::test]
async fn an_item_due_while_closed_waits_for_the_opening() {
    let c = conv::setup().await;
    handed_over(&c).await;
    set(&c, OVERDUE).await;
    // open only the day after tomorrow (UTC): closed now, also when the day turns during the test
    let day = chrono::Datelike::weekday(&chrono::Utc::now()).num_days_from_monday() as usize;
    let open = ["mon", "tue", "wed", "thu", "fri", "sat", "sun"][(day + 2) % 7];
    let mut weekly = serde_json::Map::new();
    weekly.insert(open.into(), json!([{"from": "09:00", "to": "17:00"}]));
    let t = json!({"first_response_min": 30, "resolve_min": 120});
    // a job that was never released: Production reads the working row
    sqlx::query(
        "INSERT INTO handover_policy (tenant_id, job_id, targets, hours, updated_by) \
         VALUES ($1, $2, $3, $4, 'test')",
    )
    .bind(c.t)
    .bind(c.job)
    .bind(json!({"high": t, "normal": t, "low": t}))
    .bind(json!({"timezone": "UTC", "weekly": weekly, "use_tenant_calendar": false, "out_of_hours": "queue"}))
    .execute(&c.e.owner)
    .await
    .unwrap();
    sweep(&c).await;
    assert!(c.edge.notes().is_empty());
    let i = item(&c).await;
    assert_eq!(i["overdue_at"], Value::Null, "{i}");
    let due: chrono::DateTime<chrono::Utc> =
        serde_json::from_value(i["reminder_due_at"].clone()).unwrap();
    assert!(
        due > chrono::Utc::now() + chrono::Duration::hours(20),
        "{i}"
    );
}

/// CHAT-OVERDUE-1: a refused post is tried again and the item counts as overdue once.
#[tokio::test]
async fn a_failed_post_is_retried() {
    let c = conv::setup().await;
    handed_over(&c).await;
    set(&c, OVERDUE).await;
    c.edge.note_answers(&[502]);
    sweep(&c).await;
    let i = item(&c).await;
    assert_eq!(i["reminders_sent"], 0, "{i}");
    assert_eq!(i["reminder_attempts"], 1, "{i}");
    let overdue_at = i["overdue_at"].clone();
    assert!(overdue_at.is_string(), "{i}");
    set(&c, DUE_NOW).await;
    sweep(&c).await;
    let i = item(&c).await;
    assert_eq!(i["reminders_sent"], 1, "{i}");
    assert_eq!(i["overdue_at"], overdue_at, "counted once");
}

/// CHAT-OVERDUE-1: an item without a topic still counts as overdue (the metric's stamp), and nothing is posted.
#[tokio::test]
async fn an_item_without_a_topic_still_counts_as_overdue() {
    let c = conv::setup().await;
    handed_over(&c).await;
    set(&c, OVERDUE).await;
    sqlx::query("DELETE FROM channel_conversation_refs WHERE side = 'worker' AND tenant_id = $1")
        .bind(c.t)
        .execute(&c.e.owner)
        .await
        .unwrap();
    sweep(&c).await;
    let i = item(&c).await;
    assert!(i["overdue_at"].is_string(), "{i}");
    assert_eq!(i["reminder_state"], "failed", "{i}");
    assert_eq!(i["reminder_error"], "no_thread", "{i}");
    assert!(c.edge.notes().is_empty());
}

//! Visitor facts behind the rich Telegram handover card (crate::conversations::visitor_card): `prior_topics`
//! counts only earlier handovers from the same network that opened a **Telegram** worker topic — a helpdesk-only
//! worker ref is not a topic. Real Postgres 19.
use crate::common;

use agent_api::conversations::visitor_card;
use axum::http::StatusCode;
use common::conv::{self, Ctx};
use serde_json::json;

const BOT_TOKEN: &str = "123456789:test-not-a-real-bot-token-000000";
const WEBHOOK_SECRET: &str = "test-webhook-secret-0001";
const CHAT_ID: i64 = -1004368404922;

/// A verified helpdesk worker binding on j1: a handover is notified to it and stores a `helpdesk` worker ref.
async fn helpdesk_worker(c: &Ctx) {
    let (s, b) = c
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
    c.verify_all().await;
}

/// A verified Telegram worker binding on j1: a handover opens a topic (`thread-{item}` from the fake edge) and
/// stores a `telegram` worker ref.
async fn telegram_worker(c: &Ctx) {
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
}

/// A conversation on web chat `wc` whose customer asked for a person: (conversation id, item id).
async fn queued(c: &Ctx, wc: &str) -> (String, String) {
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

/// Wait until the worker thread ref of `item` on `channel` is stored.
async fn wait_worker_ref(c: &Ctx, item: &str, channel: &str) {
    for _ in 0..common::DETACHED_POLLS {
        let n: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM channel_conversation_refs \
              WHERE item_id = $1 AND side = 'worker' AND channel = $2",
        )
        .bind(item)
        .bind(channel)
        .fetch_one(&c.e.owner)
        .await
        .unwrap();
        if n > 0 {
            return;
        }
        tokio::time::sleep(std::time::Duration::from_millis(25)).await;
    }
    panic!("no {channel} worker ref stored for {item}");
}

#[tokio::test]
async fn prior_topics_counts_only_earlier_telegram_worker_refs_from_the_same_network() {
    let c = conv::setup().await;

    // 1) a handover notified only to a helpdesk worker binding: a worker ref, but not a Telegram topic
    helpdesk_worker(&c).await;
    let (conv_h, item_h) = queued(&c, "wc-h").await;
    wait_worker_ref(&c, &item_h, "helpdesk").await;

    // 2) and 3) two more handovers from the same network, now with a Telegram worker binding too
    telegram_worker(&c).await;
    let (conv_a, item_a) = queued(&c, "wc-a").await;
    wait_worker_ref(&c, &item_a, "telegram").await;
    let (conv_c, item_c) = queued(&c, "wc-c").await;
    wait_worker_ref(&c, &item_c, "telegram").await;

    // same network (one ip_hash) and ordered session starts: wc-h, wc-a, wc-c
    let ip_hash = vec![0xabu8; 32];
    for (conv, ago_mins) in [(&conv_h, 3i32), (&conv_a, 2i32), (&conv_c, 1i32)] {
        let n = sqlx::query(
            "UPDATE web_chat_session SET ip_hash = $1, created_at = now() - make_interval(mins => $3), \
                    last_seen_at = now() \
              WHERE conversation_id = $2",
        )
        .bind(&ip_hash)
        .bind(conv)
        .bind(ago_mins)
        .execute(&c.e.owner)
        .await
        .unwrap()
        .rows_affected();
        assert_eq!(n, 1, "one session row for {conv}");
    }

    let mut conn = c.e.owner.acquire().await.unwrap();
    let facts = visitor_card::session_facts(
        &mut conn,
        &conv_c,
        &item_c,
        Some("Femke"),
        chrono::Utc::now(),
    )
    .await
    .expect("session facts");
    assert_eq!(
        facts.prior_sessions,
        Some(2),
        "both earlier sessions from the same network: {facts:?}"
    );
    assert_eq!(
        facts.prior_topics,
        Some(1),
        "only the earlier Telegram topic counts; the helpdesk-only handover is not a topic: {facts:?}"
    );
}

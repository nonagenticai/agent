//! The drain's requeue (turn::requeue): a turn whose failure notice could not be stored puts the ids it consumed
//! back on the inbox so the sweeper runs it again, bounded by a per-conversation budget so a permanently failing
//! turn cannot loop forever. Redis only (one test server per binary, a unique prefix per test).
use agent_api::runtime::Bus;
use agent_api::turn;

use crate::redis_env as r;

async fn state(bus: &Bus, conv: &str, id: &str) -> String {
    let v: Option<String> = redis::cmd("HGET")
        .arg(turn::chat_key(bus, conv, ":msgs"))
        .arg(id)
        .query_async(&mut bus.conn())
        .await
        .unwrap();
    v.unwrap_or_default()
}

async fn inbox(bus: &Bus, conv: &str) -> Vec<String> {
    redis::cmd("LRANGE")
        .arg(turn::chat_key(bus, conv, ":inbox"))
        .arg(0)
        .arg(-1)
        .query_async(&mut bus.conn())
        .await
        .unwrap()
}

/// A turn took `m1`, `m2` (their state is the taken instant) and its failure notice could not be stored.
#[tokio::test]
async fn a_failed_turn_puts_its_consumed_ids_back_on_the_inbox_in_order() {
    let root = r::root("requeue").await;
    let bus = root.scoped(&r::scope_a());
    let conv = "conv-requeue";
    for id in ["m1", "m2"] {
        let _: i64 = redis::cmd("HSET")
            .arg(turn::chat_key(&bus, conv, ":msgs"))
            .arg(id)
            .arg(1_700_000_000_123_i64)
            .query_async(&mut bus.conn())
            .await
            .unwrap();
    }
    let ids = ["m1".to_owned(), "m2".to_owned()];
    assert!(turn::requeue(&bus, conv, &ids).await.unwrap());
    assert_eq!(inbox(&bus, conv).await, ids);
    assert_eq!(state(&bus, conv, "m1").await, "q");
    assert_eq!(state(&bus, conv, "m2").await, "q");
}

/// The budget: five requeues in the window, then the ids stay consumed (the turn's failure is not transient).
#[tokio::test]
async fn the_requeue_budget_stops_a_permanently_failing_turn() {
    let root = r::root("requeue-budget").await;
    let bus = root.scoped(&r::scope_a());
    let conv = "conv-budget";
    let ids = ["m1".to_owned()];
    for n in 0..5 {
        assert!(
            turn::requeue(&bus, conv, &ids).await.unwrap(),
            "requeue {n} is inside the budget"
        );
    }
    assert!(!turn::requeue(&bus, conv, &ids).await.unwrap());
}

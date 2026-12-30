//! The web chat customer stream on agent-api (crate::conversations::webchat_stream): its frames never reach the
//! staff job and conversation feeds, a stream holds no database connection, and the route is capped per process
//! ([`STREAM_SLOTS`]), and a staff reply's display name rides the customer's event. Its own test binary: the process-wide cap is filled here and must not starve other tests.
//! Real Postgres 18.
use crate::common;

use std::time::Duration;

use agent_api::channels::core::{DeliverKind, InboundResp};
use agent_api::conversations::answer_sweeper;
use agent_api::conversations::hub::Frame;
use agent_api::conversations::webchat_stream::{EVENT, STREAM_SLOTS, published};
use agent_api::interaction::{ConversationRef, Scope};
use axum::body::Body;
use axum::http::StatusCode;
use common::conv::{self, EDGE_KEY};
use common::{get, person};
use http_body_util::BodyExt;
use serde_json::json;
use tower::ServiceExt;

const WAIT: Duration = Duration::from_secs(5);

/// Read `body` until `want` arrived (or the stream ended / [`WAIT`] passed); everything read.
async fn read_until(body: &mut Body, want: &str) -> String {
    let mut seen = String::new();
    let deadline = tokio::time::Instant::now() + WAIT;
    while !seen.contains(want) {
        let Ok(Some(frame)) = tokio::time::timeout_at(deadline, body.frame()).await else {
            break;
        };
        if let Ok(d) = frame.unwrap().into_data() {
            seen.push_str(&String::from_utf8_lossy(&d));
        }
    }
    seen
}

#[tokio::test]
async fn staff_feeds_never_carry_web_chat_customer_frames() {
    let c = conv::setup().await;
    let (id, _) = c.customer_case("wc-1", "m1", "Hello").await;
    let token = person("u-admin", &[]);
    for path in [
        "/api/jobs/j1/events".to_string(),
        format!("/api/jobs/j1/conversations/{id}/events"),
    ] {
        let r =
            c.e.app
                .clone()
                .oneshot(get(&path, Some(&token)))
                .await
                .unwrap();
        assert_eq!(r.status(), StatusCode::OK, "{path}");
        let mut body = r.into_body();
        let frame = |event: &'static str, text: &str| Frame {
            tenant: c.t,
            job_id: c.job,
            conversation_id: Some(id.clone()),
            event,
            data: json!({"conversation_id": id, "text": text}),
        };
        // the customer-facing copy first, then a staff frame: the feed shows the second only
        c.e.state
            .events
            .publish(frame(EVENT, "customer-facing copy"));
        c.e.state.events.publish(frame("owner", "staff sentinel"));
        let seen = read_until(&mut body, "staff sentinel").await;
        assert!(seen.contains("event: owner"), "{path}: {seen}");
        assert!(!seen.contains("customer-facing copy"), "{path}: {seen}");
        assert!(!seen.contains("event: webchat"), "{path}: {seen}");
    }
}

#[tokio::test]
async fn the_stream_holds_no_database_connection_and_is_capped_per_process() {
    let c = conv::setup().await;
    let (id, _) = c.customer_case("wc-1", "m1", "Hello").await;
    let q = format!("tenant={}&job_id={}&binding_id={}", c.t, c.job, c.wc);
    let url = format!("/api/internal/channel/webchat/conversations/{id}/events?{q}");
    let open = || tokio::time::timeout(WAIT, c.e.app.clone().oneshot(get(&url, Some(EDGE_KEY))));

    // more open streams than the pool has connections (10): each open still gets one, and the database still
    // answers while they all stay open
    let mut held = Vec::new();
    for n in 0..12 {
        let r = open()
            .await
            .unwrap_or_else(|_| panic!("stream {n} waited on the pool"))
            .unwrap();
        assert_eq!(r.status(), StatusCode::OK, "stream {n}");
        held.push(r.into_body());
    }
    let (s, b) = tokio::time::timeout(
        WAIT,
        c.internal_get(&format!(
            "/api/internal/channel/conversations/{id}/messages?{q}"
        )),
    )
    .await
    .expect("a pooled connection is free while the streams are open");
    assert_eq!(s, StatusCode::OK, "{b}");
    drop(held);

    // a full process refuses at once, before touching the database
    let all = STREAM_SLOTS
        .try_acquire_many(STREAM_SLOTS.available_permits() as u32)
        .unwrap();
    let r = open().await.unwrap().unwrap();
    assert_eq!(r.status(), StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(
        r.headers().get("retry-after").and_then(|v| v.to_str().ok()),
        Some("5")
    );
    let b = r.into_body().collect().await.unwrap().to_bytes();
    let v: serde_json::Value = serde_json::from_slice(&b).unwrap();
    assert_eq!(conv::code(&v), "unavailable");
    drop(all);
    let r = open().await.unwrap().unwrap();
    assert_eq!(r.status(), StatusCode::OK, "a freed slot is usable again");
}

#[tokio::test]
async fn a_staff_reply_carries_its_display_name_to_the_customer_stream() {
    let c = conv::setup().await;
    let (id, _) = c.customer_case("wc-1", "m1", "Hello").await;
    let q = format!("tenant={}&job_id={}&binding_id={}", c.t, c.job, c.wc);
    let url = format!("/api/internal/channel/webchat/conversations/{id}/events?{q}");
    let r = tokio::time::timeout(WAIT, c.e.app.clone().oneshot(get(&url, Some(EDGE_KEY))))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(r.status(), StatusCode::OK);
    let mut body = r.into_body();
    let s = Scope {
        tenant: c.t,
        job_id: c.job,
        job_key: "j1".to_string(),
    };
    let cref = ConversationRef {
        channel: "web_chat".into(),
        id: "wc-1".into(),
        route: Default::default(),
    };
    let st = &c.e.state;
    published(
        st,
        &s,
        &id,
        &cref,
        DeliverKind::Text,
        "From staff",
        Some(" Mara "),
        "m_1",
        None,
        None,
    )
    .await;
    published(
        st,
        &s,
        &id,
        &cref,
        DeliverKind::Text,
        "Blank name",
        Some("  "),
        "m_2",
        None,
        None,
    )
    .await;
    published(
        st,
        &s,
        &id,
        &cref,
        DeliverKind::HandoverNotice,
        "A colleague replies within about 15 minutes.",
        None,
        "m_3",
        Some(15),
        None,
    )
    .await;
    let seen = read_until(&mut body, "m_3").await;
    let events: Vec<serde_json::Value> = seen
        .lines()
        .filter_map(|l| l.strip_prefix("data:"))
        .filter_map(|d| serde_json::from_str(d.trim()).ok())
        .collect();
    let by_id = |i: &str| {
        events
            .iter()
            .find(|v| v["id"] == i)
            .cloned()
            .unwrap_or_else(|| panic!("no event {i} in {seen}"))
    };
    assert_eq!(by_id("m_1")["name"], "Mara", "{seen}");
    assert!(by_id("m_2").get("name").is_none(), "{seen}");
    assert_eq!(by_id("m_3")["kind"], "handover_notice", "{seen}");
    assert_eq!(by_id("m_3")["eta_minutes"], 15, "{seen}");
    assert!(
        by_id("m_3")["text"]
            .as_str()
            .is_some_and(|t| t.contains("15 minutes")),
        "{seen}"
    );
    assert!(by_id("m_3").get("name").is_none(), "{seen}");
}

/// Direct-delivery carrier test: an answer delivered through `answer_sweeper::deliver_answer` →
/// `staff::notify_customer` → `webchat_stream::published` carrying `retry_after_s` puts the hint on the customer
/// webchat SSE frame data (and the edge proxy relays it). This is not the synchronous webchat turn reply path, which
/// returns the hint in HTTP JSON/`Retry-After` (core-linked) or in-process JSON/header/SSE `done` frame.
#[tokio::test]
async fn a_delivered_answer_carries_retry_after_to_the_customer_stream() {
    let c = conv::setup().await;
    let (id, case_id) = c.customer_case("wc-1", "m1", "Hello").await;
    let q = format!("tenant={}&job_id={}&binding_id={}", c.t, c.job, c.wc);
    let url = format!("/api/internal/channel/webchat/conversations/{id}/events?{q}");
    let r = tokio::time::timeout(WAIT, c.e.app.clone().oneshot(get(&url, Some(EDGE_KEY))))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(r.status(), StatusCode::OK);
    let mut body = r.into_body();
    let s = Scope {
        tenant: c.t,
        job_id: c.job,
        job_key: "j1".to_string(),
    };
    let answer = InboundResp::Answered {
        conversation_id: id.clone(),
        case_id,
        text: "The image service is busy right now.".into(),
        citations: Vec::new(),
        retry_after_s: Some(5),
    };
    answer_sweeper::deliver_answer(&c.e.state, &s, &id, &answer)
        .await
        .unwrap();
    let seen = read_until(&mut body, "retry_after_s").await;
    let events: Vec<serde_json::Value> = seen
        .lines()
        .filter_map(|l| l.strip_prefix("data:"))
        .filter_map(|d| serde_json::from_str(d.trim()).ok())
        .collect();
    let event = events
        .iter()
        .find(|v| v["text"] == "The image service is busy right now.")
        .unwrap_or_else(|| panic!("no answer event in {seen}"));
    assert_eq!(event["kind"], "text", "{seen}");
    assert_eq!(
        event["retry_after_s"],
        json!(5),
        "the customer stream frame carries the hint: {seen}"
    );
}

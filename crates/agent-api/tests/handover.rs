//! B12 handover queue and console (crate::conversations): the queue shape (web `HandoverQueue`), the D64 state machine
//! and its error codes (closed by SW T4's Resolve or T2's Hand back), assignment rules, the one staff-message path (SW T3 Send) delivering through the (fake) edge
//! and keeping the message when delivery fails, handOverCase, and the console codes. Ownership changes go through SW T2's Take /
//! Assign / Hand back (claim, take over and take next are retired). Real Postgres 18.
use crate::common;

use std::sync::atomic::Ordering;

use agent_api::conversations::{handover, note_mirror, store};
use axum::http::StatusCode;
use common::conv::{self, Ctx, code};
use serde_json::{Value, json};
use uuid::Uuid;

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

async fn post(c: &Ctx, path: &str, sub: &str, body: Value) -> (StatusCode, Value) {
    c.call("POST", path, sub, body).await
}

#[tokio::test]
async fn queue_has_the_web_shape() {
    let c = conv::setup().await;
    let (_, item) = queued(&c, "wc-1").await;
    let (s, q) = c.get("/api/jobs/j1/handover", "u-obs").await;
    assert_eq!(s, StatusCode::OK, "{q}");
    assert!(q["now"].is_string() && q["next"].is_null(), "{q}");
    let items = q["items"].as_array().unwrap();
    assert_eq!(items.len(), 1);
    let h = &items[0];
    assert_eq!(h["id"], item.as_str());
    assert_eq!(h["state"], "queued");
    assert_eq!(h["reason"], "customer_asked");
    assert_eq!(h["channel"], "web_chat");
    assert_eq!(h["case_ref"], "CS-1");
    assert_eq!(h["assignee"], Value::Null);
    for k in [
        "case_type",
        "subject",
        "customer",
        "order_id",
        "trigger",
        "priority",
        "queued_at",
        "first_response_at",
        "closed_at",
        "first_response_due",
        "resolve_due",
        "assignee_name",
        "release_id",
        "queue",
        "confidence",
        "agent_did",
        "collected",
        "suggested_next",
        "proposal_hint",
        "feedback",
    ] {
        assert!(h.get(k).is_some(), "missing {k}: {h}");
    }
    let hist = h["history"].as_array().unwrap();
    assert_eq!(hist.len(), 1);
    assert_eq!(hist[0]["from"], Value::Null);
    assert_eq!(hist[0]["to"], "queued");
    assert_eq!(hist[0]["actor"], "agent");
    assert_eq!(h["messages"][0]["from"], "customer");
    let subs: Vec<&str> = q["assignees"]
        .as_array()
        .unwrap()
        .iter()
        .map(|a| a["sub"].as_str().unwrap())
        .collect();
    assert_eq!(
        subs,
        ["u-admin", "u-agent", "u-agent2", "u-mgr"],
        "support_agent and support_manager holders only"
    );
    // filters
    let (_, q) = c.get("/api/jobs/j1/handover?state=resolved", "u-obs").await;
    assert_eq!(q["items"].as_array().unwrap().len(), 0);
    let (_, q) = c
        .get("/api/jobs/j1/handover?state=open&assignee=none", "u-obs")
        .await;
    assert_eq!(q["items"].as_array().unwrap().len(), 1);
    let (s, q) = c.get("/api/jobs/j1/handover?state=bogus", "u-obs").await;
    assert_eq!(
        (s, code(&q)),
        (StatusCode::UNPROCESSABLE_ENTITY, "invalid_query")
    );
}

#[tokio::test]
async fn transitions_and_their_codes() {
    // the free state route is retired (SW T4): items close by Resolve or Hand back, and the customer's answer moves
    // `waiting_customer → assigned` by itself (tests/b4/handover.rs `customer_reply_moves_waiting_to_assigned`)
    let c = conv::setup().await;
    let (conv_id, item) = queued(&c, "wc-1").await;
    // a queued item cannot be resolved before it is taken (the old `assign_first`)
    let (s, b) = c
        .resolve(&item, "u-agent", json!({"outcome": "resolved"}))
        .await;
    assert_eq!((s, code(&b)), (StatusCode::CONFLICT, "invalid_transition"));
    let (s, b) = c.assign(&conv_id, "u-mgr", "u-obs", "queue").await;
    assert_eq!(
        (s, code(&b)),
        (StatusCode::UNPROCESSABLE_ENTITY, "not_assignable")
    );
    let (s, b) = c.assign(&conv_id, "u-agent", "u-agent", "queue").await;
    assert_eq!(s, StatusCode::FORBIDDEN, "{b}");
    assert_eq!(b["error"]["missing_role"], "support_manager");
    let (s, b) = c.assign(&conv_id, "u-mgr", "u-agent", "queue").await;
    assert_eq!(s, StatusCode::OK, "{b}");
    assert_eq!(b["owner"], "user:u-agent", "{b}");
    let (_, q) = c.get("/api/jobs/j1/handover", "u-obs").await;
    let h = &q["items"][0];
    assert_eq!(
        (h["state"].as_str(), h["assignee"].as_str()),
        (Some("assigned"), Some("u-agent"))
    );
    assert_eq!(h["history"][1]["assignee"], "u-agent");
    // the queue no longer owns it: a second Assign expecting the queue is refused
    let (s, b) = c.assign(&conv_id, "u-mgr", "u-agent", "queue").await;
    assert_eq!((s, code(&b)), (StatusCode::CONFLICT, "owner_changed"));
    let (s, b) = c
        .resolve(&item, "u-agent", json!({"outcome": "fixed"}))
        .await;
    assert_eq!(
        (s, code(&b)),
        (StatusCode::UNPROCESSABLE_ENTITY, "invalid_outcome")
    );
    let (s, b) = c.hand_back(&conv_id, "u-agent", " ").await;
    assert_eq!(
        (s, code(&b)),
        (StatusCode::UNPROCESSABLE_ENTITY, "note_required")
    );
    let (s, b) = c
        .resolve("HO-99", "u-agent", json!({"outcome": "resolved"}))
        .await;
    assert_eq!((s, code(&b)), (StatusCode::NOT_FOUND, "case_not_found"));
    let (s, b) = c.take(&conv_id, "u-agent2", "queue").await;
    assert_eq!((s, code(&b)), (StatusCode::CONFLICT, "owner_changed"));
    let (s, b) = c.hand_back(&conv_id, "u-agent", "use the FAQ").await;
    assert_eq!(s, StatusCode::OK, "{b}");
    assert_eq!(b["owner"], "agent", "{b}");
    let h = c.item(&item).await;
    assert_eq!(h["state"], "returned_to_agent", "{h}");
    assert!(h["closed_at"].is_string(), "{h}");
    assert_eq!(c.texts("SELECT status FROM agent_case").await, ["open"]);
    // closed: neither its last owner nor anyone else resolves it now
    let (s, b) = c
        .resolve(&item, "u-agent", json!({"outcome": "resolved"}))
        .await;
    assert_eq!((s, code(&b)), (StatusCode::CONFLICT, "closed"));
    // returned to the agent: it answers the next message (D109: the runtime; this job has no live release)
    let (s, b) = c.inbound("wc-1", "wc-1-2", "ok?").await;
    assert_eq!((s, code(&b)), (StatusCode::CONFLICT, "job_not_live"), "{b}");
    let n: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM audit_event \
          WHERE action IN ('conversation.assign', 'conversation.hand_back', 'conversation.resolve')",
    )
    .fetch_one(&c.e.owner)
    .await
    .unwrap();
    assert_eq!(n, 2);
}

/// The unassigned queued item to take next (`handover::next_unassigned`, the queue order Take next used).
async fn next_unassigned(c: &Ctx) -> Option<String> {
    let mut tx = store::begin_job(&c.e.state.db, c.t, c.job).await.unwrap();
    let it = handover::next_unassigned(&mut tx).await.unwrap();
    tx.commit().await.unwrap();
    it.map(|i| i.id)
}

#[tokio::test]
async fn next_unassigned_order_is_priority_then_age() {
    let c = conv::setup().await;
    let (first_conv, first) = queued(&c, "wc-1").await;
    let (second_conv, second) = queued(&c, "wc-2").await;
    sqlx::query("UPDATE agent_handover_items SET priority = 'high' WHERE id = $1")
        .bind(&second)
        .execute(&c.e.owner)
        .await
        .unwrap();
    assert_eq!(
        next_unassigned(&c).await.as_deref(),
        Some(second.as_str()),
        "high priority first"
    );
    let (s, b) = c.take(&second_conv, "u-agent", "queue").await;
    assert_eq!(s, StatusCode::OK, "{b}");
    assert_eq!(next_unassigned(&c).await.as_deref(), Some(first.as_str()));
    let (s, b) = c.take(&first_conv, "u-agent2", "queue").await;
    assert_eq!(s, StatusCode::OK, "{b}");
    assert_eq!(b["owner"], "user:u-agent2");
    assert_eq!(next_unassigned(&c).await, None, "nothing left unassigned");
}

#[tokio::test]
async fn reply_is_stored_and_delivered_through_the_edge() {
    let c = conv::setup().await;
    let (conv_id, item) = queued(&c, "wc-1").await;
    let (s, b) = c
        .send_message(&conv_id, "u-agent", "reply", "Hello", None)
        .await;
    assert_eq!((s, code(&b)), (StatusCode::FORBIDDEN, "not_owner"));
    c.take(&conv_id, "u-agent", "queue").await;
    let (s, b) = c
        .send_message(&conv_id, "u-agent", "reply", "  ", None)
        .await;
    assert_eq!(
        (s, code(&b)),
        (StatusCode::UNPROCESSABLE_ENTITY, "empty_message")
    );
    let (s, b) = c
        .send_message(&conv_id, "u-agent2", "reply", "Hi", None)
        .await;
    assert_eq!((s, code(&b)), (StatusCode::FORBIDDEN, "not_owner"));
    let (s, b) = c
        .send_message(&conv_id, "u-agent", "reply", "Hi, Anna here.", None)
        .await;
    assert_eq!(s, StatusCode::OK, "{b}");
    assert_eq!(
        (b["kind"].as_str(), b["delivery"].as_str()),
        (Some("staff"), Some("delivered")),
        "{b}"
    );
    let b = queue_item(&c, &item).await;
    assert_eq!(b["state"], "waiting_customer");
    assert!(b["first_response_at"].is_string());
    let last = b["messages"].as_array().unwrap().last().unwrap().clone();
    assert_eq!(
        (last["from"].as_str(), last["text"].as_str()),
        (Some("staff"), Some("Hi, Anna here."))
    );
    let d = c.edge.delivered();
    assert_eq!(d.len(), 1, "{d:?}");
    assert_eq!(d[0]["conversation"]["id"], "wc-1");
    assert_eq!(d[0]["conversation"]["channel"], "web_chat");
    assert_eq!(
        d[0]["message"],
        json!({"kind": "text", "text": "Hi, Anna here."})
    );
    assert_eq!(c.edge.unauthorized.load(Ordering::SeqCst), 0);
    // the customer answers: back to assigned
    c.inbound("wc-1", "wc-1-2", "thanks, and?").await;
    let (_, q) = c.get("/api/jobs/j1/handover", "u-obs").await;
    assert_eq!(q["items"][0]["state"], "assigned");
    let audit: Vec<Value> = sqlx::query_scalar(
        "SELECT details FROM audit_event WHERE action = 'conversation.staff_reply'",
    )
    .fetch_all(&c.e.owner)
    .await
    .unwrap();
    assert_eq!(audit.len(), 1);
    assert_eq!(audit[0]["conversation_id"], conv_id.as_str());
    assert!(!audit[0].to_string().contains("Anna"), "no text in audit");
}

/// The customer sees the staff member's display name on a staff reply (web chat shows it), never an email or the
/// Keycloak sub: a member without a display name is named by its email in the console, and is sent without a name.
#[tokio::test]
async fn a_staff_reply_carries_the_display_name_never_the_email() {
    let c = conv::setup().await;
    let (conv_id, _) = queued(&c, "wc-1").await;
    c.take(&conv_id, "u-agent", "queue").await;
    named(&c, Some("Mara")).await;
    let (s, b) = c
        .send_message(&conv_id, "u-agent", "reply", "Hi, Mara here.", None)
        .await;
    assert_eq!(s, StatusCode::OK, "{b}");
    named(&c, None).await;
    let (s, b) = c
        .send_message(&conv_id, "u-agent", "reply", "Still here.", None)
        .await;
    assert_eq!(s, StatusCode::OK, "{b}");
    let d = c.edge.delivered();
    assert_eq!(d.len(), 2, "{d:?}");
    assert_eq!(
        d[0]["message"],
        json!({"kind": "text", "text": "Hi, Mara here.", "name": "Mara"})
    );
    // the console names this member by its email (agent@alpha.example): the customer gets no name
    assert_eq!(
        d[1]["message"],
        json!({"kind": "text", "text": "Still here."})
    );
}

async fn named(c: &Ctx, name: Option<&str>) {
    sqlx::query("UPDATE users SET display_name = $2 WHERE sub = $1")
        .bind("u-agent")
        .bind(name)
        .execute(&c.e.owner)
        .await
        .unwrap();
}

#[tokio::test]
async fn a_failed_delivery_keeps_the_message() {
    let c = conv::setup().await;
    let (conv_id, _) = queued(&c, "wc-1").await;
    c.take(&conv_id, "u-agent", "queue").await;
    c.edge.fail.store(true, Ordering::SeqCst);
    let (s, b) = c
        .send_message(&conv_id, "u-agent", "reply", "Are you still there?", None)
        .await;
    // SW T3: kept and answered 202 with the failed delivery, not an error
    assert_eq!(
        (s, b["delivery"].as_str()),
        (StatusCode::ACCEPTED, Some("failed")),
        "{b}"
    );
    let staff: Vec<String> = sqlx::query_scalar(
        "SELECT text FROM conversation_message WHERE conversation_id = $1 AND role = 'staff'",
    )
    .bind(&conv_id)
    .fetch_all(&c.e.owner)
    .await
    .unwrap();
    assert_eq!(staff, ["Are you still there?"]);
}

#[tokio::test]
async fn hand_over_and_take_a_case() {
    let c = conv::setup().await;
    let (conv_id, _) = c.customer_case("wc-1", "m1", "Where is my parcel?").await;
    let (s, b) = post(
        &c,
        "/api/jobs/j1/cases/CS-1/handover",
        "u-agent",
        json!({"reason": "angry customer"}),
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{b}");
    assert_eq!(b["status"], "handover");
    assert_eq!(
        c.texts("SELECT reason || ':' || trigger FROM agent_handover_items")
            .await,
        ["staff_decision:manual handover by u-agent: angry customer"]
    );
    let (s, b) = post(
        &c,
        "/api/jobs/j1/cases/CS-1/handover",
        "u-agent",
        json!({"reason": "x"}),
    )
    .await;
    assert_eq!((s, code(&b)), (StatusCode::CONFLICT, "already_handed_over"));
    let (s, b) = post(
        &c,
        "/api/jobs/j1/cases/CS-9/handover",
        "u-agent",
        json!({"reason": "x"}),
    )
    .await;
    assert_eq!((s, code(&b)), (StatusCode::NOT_FOUND, "case_not_found"));
    let (s, b) = c.take(&conv_id, "u-agent2", "queue").await;
    assert_eq!(s, StatusCode::OK, "{b}");
    assert_eq!(b["owner"], "user:u-agent2");
    let (_, d) = c.get("/api/jobs/j1/cases/CS-1", "u-obs").await;
    assert_eq!(d["case"]["assignee"], "u-agent2", "{d}");
    let (s, b) = c.take(&conv_id, "u-agent", "queue").await;
    assert_eq!((s, code(&b)), (StatusCode::CONFLICT, "owner_changed"));
    // resolve, then a closed case cannot be handed over
    let (s, b) = c
        .resolve("HO-1", "u-agent2", json!({"outcome": "resolved"}))
        .await;
    assert_eq!(s, StatusCode::OK, "{b}");
    let (s, b) = post(
        &c,
        "/api/jobs/j1/cases/CS-1/handover",
        "u-agent",
        json!({"reason": "x"}),
    )
    .await;
    assert_eq!((s, code(&b)), (StatusCode::CONFLICT, "case_closed"));
    // resolved: the agent owns it again, nothing is queued
    let (s, b) = c.take(&conv_id, "u-agent", "queue").await;
    assert_eq!((s, code(&b)), (StatusCode::CONFLICT, "owner_changed"));
    assert_eq!(b["error"]["owner"]["owner"], "agent", "{b}");
}

#[tokio::test]
async fn console_owner_codes() {
    let c = conv::setup().await;
    let (id, _) = c.customer_case("wc-1", "m1", "Hi").await;
    let (s, page) = c.get("/api/jobs/j1/console/conversations", "u-obs").await;
    assert_eq!(s, StatusCode::OK, "{page}");
    let row = &page["items"][0];
    assert_eq!(row["conversation_id"], id.as_str());
    assert_eq!(row["owner"]["owner"], "agent");
    assert!(
        row.get("control").is_none(),
        "the owner replaces control: {row}"
    );
    assert_eq!(row["last_message"]["role"], "customer");
    assert!(page["next"].is_null());
    let (s, b) = c.send_message(&id, "u-agent", "reply", "hi", None).await;
    assert_eq!((s, code(&b)), (StatusCode::FORBIDDEN, "not_owner"));
    let (s, b) = c.hand_back(&id, "u-agent", "x").await;
    assert_eq!((s, code(&b)), (StatusCode::FORBIDDEN, "not_owner"));
    let (s, b) = c.take(&id, "u-agent", "agent").await;
    assert_eq!(s, StatusCode::OK, "{b}");
    let (s, b) = c.take(&id, "u-agent", "user:u-agent").await;
    assert_eq!(s, StatusCode::OK, "idempotent for the owner: {b}");
    let (s, b) = c.take(&id, "u-agent2", "agent").await;
    assert_eq!((s, code(&b)), (StatusCode::CONFLICT, "owner_changed"));
    let (s, b) = c.send_message(&id, "u-agent2", "reply", "hi", None).await;
    assert_eq!((s, code(&b)), (StatusCode::FORBIDDEN, "not_owner"));
    let (s, b) = c.send_message(&id, "u-agent", "reply", "", None).await;
    assert_eq!(
        (s, code(&b)),
        (StatusCode::UNPROCESSABLE_ENTITY, "empty_message")
    );
    let (s, b) = c
        .send_message(&id, "u-agent", "reply", "Taking over, one moment.", None)
        .await;
    assert_eq!(s, StatusCode::OK, "{b}");
    assert_eq!(b["kind"], "staff");
    let (_, page) = c.get("/api/jobs/j1/console/conversations", "u-obs").await;
    assert_eq!(page["items"][0]["last_message"]["role"], "staff");
    assert_eq!(c.edge.delivered().len(), 1);
    let (s, b) = c.take("conv-nope", "u-agent", "agent").await;
    assert_eq!(
        (s, code(&b)),
        (StatusCode::NOT_FOUND, "conversation_not_found")
    );
    let n: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM audit_event WHERE action IN ('conversation.take', 'conversation.staff_reply')",
    )
    .fetch_one(&c.e.owner)
    .await
    .unwrap();
    assert_eq!(n, 2);
}

#[tokio::test]
async fn concurrent_takes_have_one_winner() {
    // B12 review #2: with no control row yet, FOR UPDATE locked nothing and both takers won
    let c = conv::setup().await;
    for round in 0..5 {
        let (id, _) = c.customer_case(&format!("wc-{round}"), "m1", "Hi").await;
        let (a, b) = tokio::join!(
            c.take(&id, "u-agent", "agent"),
            c.take(&id, "u-agent2", "agent")
        );
        let mut got = [a.0, b.0];
        got.sort();
        assert_eq!(
            got,
            [StatusCode::OK, StatusCode::CONFLICT],
            "round {round}: {a:?} {b:?}"
        );
        let loser = if a.0 == StatusCode::CONFLICT {
            &a.1
        } else {
            &b.1
        };
        assert_eq!(code(loser), "owner_changed");
    }
}

/// A platform super_admin token (`sub` a Keycloak uuid, `preferred_username` `username`).
fn platform_staff(sub: &str, username: &str) -> String {
    common::sign(&json!({
        "sub": sub, "preferred_username": username, "exp": common::in_five_minutes(),
        "iss": common::TEST_ISSUER, "aud": common::TEST_AUDIENCE, "azp": common::TEST_AUDIENCE,
        "resource_access": {common::TEST_AUDIENCE: {"roles": ["super_admin"]}}
    }))
}

/// Item `item` as the queue shows it (`HandoverItem`).
async fn queue_item(c: &Ctx, item: &str) -> Value {
    let (_, q) = c.get("/api/jobs/j1/handover", "u-obs").await;
    q["items"]
        .as_array()
        .unwrap()
        .iter()
        .find(|i| i["id"] == item)
        .cloned()
        .unwrap_or_else(|| panic!("{item} not in {q}"))
}

/// `method path` with `token`, acting in the test tenant.
async fn as_token(
    c: &Ctx,
    method: &str,
    path: &str,
    token: &str,
    body: Value,
) -> (StatusCode, Value) {
    let mut r = common::json(method, path, Some(token), body);
    r.headers_mut()
        .insert("x-active-tenant-id", c.t.to_string().parse().unwrap());
    common::send(&c.e.app, r).await
}

#[tokio::test]
async fn super_admin_staff_shows_preferred_username_not_sub() {
    // B13 live acceptance: a super_admin acting in a tenant has no `users` row there and showed as its Keycloak sub
    let c = conv::setup().await;
    let sub = uuid::Uuid::new_v4().to_string();
    let tok = platform_staff(&sub, "george");
    let (conv_id, item) = queued(&c, "wc-sa").await;
    let (s, b) = as_token(
        &c,
        "POST",
        &format!("/api/jobs/j1/conversations/{conv_id}/take"),
        &tok,
        json!({"expected_owner": "queue"}),
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{b}");
    assert_eq!(b["item_id"], item.as_str());
    assert_eq!(b["owner"], format!("user:{sub}"));
    let b = queue_item(&c, &item).await;
    assert_eq!(b["assignee"], sub.as_str());
    assert_eq!(b["assignee_name"], "george (platform)", "{b}");
    let took = b["history"]
        .as_array()
        .unwrap()
        .iter()
        .find(|h| h["actor"] == sub.as_str())
        .cloned()
        .expect("a History line by the super_admin");
    assert_eq!(took["actor_name"], "george (platform)");
    assert_eq!(took["note"], "george (platform) took it");
    let (s, b) = as_token(
        &c,
        "POST",
        &format!("/api/jobs/j1/conversations/{conv_id}/messages"),
        &tok,
        json!({"kind": "reply", "text": "Hello from the platform."}),
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{b}");
    assert_eq!(b["author_name"], "george (platform)", "{b}");
    let last = queue_item(&c, &item).await["messages"]
        .as_array()
        .unwrap()
        .last()
        .unwrap()
        .clone();
    assert_eq!(last["author"], "george (platform)", "{last}");
    // a member reading the queue and the transcript sees the name, never the sub
    let (_, q) = c.get("/api/jobs/j1/handover", "u-obs").await;
    let it = q["items"]
        .as_array()
        .unwrap()
        .iter()
        .find(|i| i["id"] == item.as_str())
        .cloned()
        .unwrap();
    assert_eq!(it["assignee_name"], "george (platform)");
    let (s, t) = c
        .get(&format!("/api/jobs/j1/conversations/{conv_id}"), "u-obs")
        .await;
    assert_eq!(s, StatusCode::OK, "{t}");
    assert!(!t["messages"].to_string().contains(&sub), "{t}");
    let stored: String = sqlx::query_scalar("SELECT name FROM actor_names WHERE sub = $1")
        .bind(&sub)
        .fetch_one(&c.e.owner)
        .await
        .unwrap();
    assert_eq!(stored, "george (platform)");
}

#[tokio::test]
async fn member_name_still_wins() {
    // a super_admin who is also a member of the tenant is named by its `users` row
    let c = conv::setup().await;
    let sub = uuid::Uuid::new_v4().to_string();
    common::insert_user(&c.e.owner, &sub, c.t, "support_agent").await;
    sqlx::query("UPDATE users SET display_name = 'Anna Member' WHERE sub = $1")
        .bind(&sub)
        .execute(&c.e.owner)
        .await
        .unwrap();
    let tok = platform_staff(&sub, "anna.sa");
    let (conv_id, item) = queued(&c, "wc-mem").await;
    let (s, b) = as_token(
        &c,
        "POST",
        &format!("/api/jobs/j1/conversations/{conv_id}/take"),
        &tok,
        json!({"expected_owner": "queue"}),
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{b}");
    assert_eq!(b["item_id"], item.as_str());
    assert_eq!(b["name"], "Anna Member", "{b}");
    let b = queue_item(&c, &item).await;
    assert_eq!(b["assignee_name"], "Anna Member", "{b}");
    assert!(
        b["history"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|h| h["actor"] == sub.as_str())
            .all(|h| h["actor_name"] == "Anna Member"),
        "{b}"
    );
    // even with a remembered platform name for the same sub
    sqlx::query("SELECT agent_actor_name_seen($1, 'anna.sa (platform)')")
        .bind(&sub)
        .execute(&c.e.owner)
        .await
        .unwrap();
    let (_, q) = c.get("/api/jobs/j1/handover", "u-obs").await;
    let it = q["items"]
        .as_array()
        .unwrap()
        .iter()
        .find(|i| i["id"] == item.as_str())
        .cloned()
        .unwrap();
    assert_eq!(it["assignee_name"], "Anna Member");
}

/// A worker binding of `kind` on j1 (verified), so a handover is announced to it.
async fn worker_binding(c: &Ctx, kind: &str, settings: Value, credential: Value) {
    let mut body = json!({"kind": kind, "side": "worker", "external_id": format!("{kind}.test#support"),
                          "label": kind, "settings": settings});
    if !credential.is_null() {
        body["credential"] = credential;
    }
    let (s, b) = c
        .call("POST", "/api/jobs/j1/channel-bindings", "u-int", body)
        .await;
    assert_eq!(s, StatusCode::CREATED, "{b}");
    c.verify_all().await;
}

async fn wait_worker_thread(c: &Ctx) {
    for _ in 0..common::DETACHED_POLLS {
        if !c
            .texts("SELECT external_id FROM channel_conversation_refs WHERE side = 'worker'")
            .await
            .is_empty()
        {
            return;
        }
        tokio::time::sleep(std::time::Duration::from_millis(25)).await;
    }
    panic!("no worker thread was stored");
}

/// A verified helpdesk worker binding on j1: a handover opens a ticket (`thread-{item}`) and notes mirror to it.
async fn helpdesk(c: &Ctx) {
    worker_binding(
        c,
        "helpdesk",
        json!({"base_url": "https://helpdesk.example", "service_user": "bot@helpdesk.example"}),
        json!({"api_key": "key-test", "api_secret": "secret-test", "webhook_secret": "wh-secret-test-0123456789"}),
    )
    .await;
}

/// A queued conversation on a helpdesk worker binding whose ticket exists: (conversation id, item id).
async fn ticketed(c: &Ctx) -> (String, String) {
    helpdesk(c).await;
    let (conv_id, item) = queued(c, "wc-1").await;
    wait_worker_thread(c).await;
    (conv_id, item)
}

/// A staff note on `conv_id` as `u-agent`: its message id.
async fn note(c: &Ctx, conv_id: &str, text: &str) -> Uuid {
    let (s, b) = c.send_message(conv_id, "u-agent", "note", text, None).await;
    assert_eq!(s, StatusCode::OK, "{b}");
    b["message_id"].as_str().unwrap().parse().unwrap()
}

/// `(mirror_state, mirror_attempts, mirror_unknown, mirror_error, mirror_ticket)` of message `id` (the owner pool).
async fn mirror_row(
    c: &Ctx,
    id: Uuid,
) -> (Option<String>, i32, bool, Option<String>, Option<String>) {
    sqlx::query_as(
        "SELECT mirror_state, mirror_attempts, mirror_unknown, mirror_error, mirror_ticket \
           FROM conversation_message WHERE message_id = $1",
    )
    .bind(id)
    .fetch_one(&c.e.owner)
    .await
    .unwrap()
}

/// Poll (25 ms steps, at most 30 s) until message `id` matches SQL condition `cond`; the fast path runs off the request.
async fn wait_mirror(c: &Ctx, id: Uuid, cond: &str) {
    for _ in 0..common::DETACHED_POLLS {
        let n: i64 = sqlx::query_scalar(sqlx::AssertSqlSafe(format!(
            "SELECT count(*) FROM conversation_message WHERE message_id = $1 AND ({cond})"
        )))
        .bind(id)
        .fetch_one(&c.e.owner)
        .await
        .unwrap();
        if n == 1 {
            return;
        }
        tokio::time::sleep(std::time::Duration::from_millis(25)).await;
    }
    panic!(
        "note {id} never reached `{cond}`: {:?}",
        mirror_row(c, id).await
    );
}

/// The fast path (or a sweep) finished and left the note waiting for its next attempt.
const RESTING: &str = "mirror_state = 'pending' AND mirror_claim IS NULL AND mirror_due_at > now() + interval '5 seconds'";

/// Make the pending note `id` due now (the owner pool bypasses RLS).
async fn force_due(c: &Ctx, id: Uuid) {
    sqlx::query(
        "UPDATE conversation_message SET mirror_due_at = now() WHERE message_id = $1 AND mirror_state = 'pending'",
    )
    .bind(id)
    .execute(&c.e.owner)
    .await
    .unwrap();
}

/// Force note `id` due and run one sweep over it.
async fn sweep(c: &Ctx, id: Uuid) {
    force_due(c, id).await;
    note_mirror::sweep_once(&c.e.state).await.unwrap();
}

/// The `mirror` of note `id` in the conversation transcript.
async fn transcript_mirror(c: &Ctx, conv_id: &str, id: Uuid) -> Value {
    let (s, b) = c
        .get(&format!("/api/jobs/j1/conversations/{conv_id}"), "u-obs")
        .await;
    assert_eq!(s, StatusCode::OK, "{b}");
    b["messages"]
        .as_array()
        .unwrap()
        .iter()
        .find(|m| m["message_id"] == id.to_string())
        .unwrap_or_else(|| panic!("{id} not in {b}"))["mirror"]
        .clone()
}

/// Take the helpdesk ref of the worker thread out; the rows as they were, to put back with [`ticket_back`].
async fn ticket_aside(c: &Ctx) -> Vec<Value> {
    let rows: Vec<Value> = sqlx::query_scalar(
        "SELECT to_jsonb(r) FROM channel_conversation_refs r WHERE r.side = 'worker' AND r.channel = 'helpdesk'",
    )
    .fetch_all(&c.e.owner)
    .await
    .unwrap();
    assert!(!rows.is_empty(), "the worker thread has a helpdesk ref");
    sqlx::query(
        "DELETE FROM channel_conversation_refs WHERE side = 'worker' AND channel = 'helpdesk'",
    )
    .execute(&c.e.owner)
    .await
    .unwrap();
    rows
}

/// Put the helpdesk refs [`ticket_aside`] took out back as they were.
async fn ticket_back(c: &Ctx, rows: &[Value]) {
    for r in rows {
        sqlx::query(
            "INSERT INTO channel_conversation_refs \
             SELECT * FROM jsonb_populate_record(NULL::channel_conversation_refs, $1)",
        )
        .bind(r)
        .execute(&c.e.owner)
        .await
        .unwrap();
    }
}

#[tokio::test]
async fn note_mirrors_to_helpdesk_ticket() {
    let c = conv::setup().await;
    let (conv_id, item) = ticketed(&c).await;
    let id = note(&c, &conv_id, "check the VAT number").await;
    // the mirror runs off the request: wait for it to settle
    wait_mirror(&c, id, "mirror_state = 'sent'").await;
    let n = c.edge.notes();
    assert_eq!(n.len(), 1, "{n:?}");
    assert_eq!(n[0]["thread"]["channel"], "helpdesk");
    assert_eq!(n[0]["thread"]["id"], format!("thread-{item}"));
    assert_eq!(n[0]["check_first"], false, "{n:?}");
    assert!(n[0]["binding_id"].is_string());
    let text = n[0]["text"].as_str().unwrap();
    assert!(
        text.starts_with("Note from ") && text.ends_with(": check the VAT number"),
        "{text}"
    );
    assert!(
        c.edge.delivered().is_empty(),
        "a note never reaches the customer's channel: {:?}",
        c.edge.delivered()
    );
    let (state, attempts, unknown, error, ticket) = mirror_row(&c, id).await;
    let b = format!("{state:?} {attempts} {unknown} {error:?} {ticket:?}");
    assert_eq!(state.as_deref(), Some("sent"), "{b}");
    assert_eq!(attempts, 1, "{b}");
    assert_eq!(ticket, Some(format!("thread-{item}")), "{b}");
    assert_eq!(error, None, "{b}");
    assert_eq!(transcript_mirror(&c, &conv_id, id).await, "sent");
}

/// Frappe down (the edge answers 502): the note stays queued, is tried again by the sweeper, and is posted once.
#[tokio::test]
async fn frappe_down_retries_until_sent() {
    let c = conv::setup().await;
    let (conv_id, _item) = ticketed(&c).await;
    c.edge.note_answers(&[502, 502]);
    let id = note(&c, &conv_id, "call back tomorrow").await;
    wait_mirror(&c, id, RESTING).await;
    let b = format!("{:?}", mirror_row(&c, id).await);
    assert_eq!(c.edge.notes().len(), 1, "{b}");
    assert_eq!(mirror_row(&c, id).await.1, 1, "{b}");
    assert_eq!(
        mirror_row(&c, id).await.3.as_deref(),
        Some("delivery_failed"),
        "the last error is kept while it retries: {b}"
    );
    assert_eq!(transcript_mirror(&c, &conv_id, id).await, "pending");
    sweep(&c, id).await;
    wait_mirror(&c, id, RESTING).await;
    assert_eq!(c.edge.notes().len(), 2);
    sweep(&c, id).await;
    let n = c.edge.notes();
    let (state, attempts, unknown, error, ticket) = mirror_row(&c, id).await;
    let b = format!("{state:?} {attempts} {unknown} {error:?} {ticket:?}");
    assert_eq!(n.len(), 3, "{n:?} {b}");
    assert_eq!(state.as_deref(), Some("sent"), "{b}");
    assert_eq!(attempts, 3, "{b}");
    assert_eq!(error, None, "a sent note carries no error: {b}");
    assert!(ticket.is_some(), "{b}");
    assert_eq!(transcript_mirror(&c, &conv_id, id).await, "sent");
}

/// A timeout (504) after the request left: the next attempt asks the edge to look the comment up before posting.
#[tokio::test]
async fn an_unknown_outcome_looks_the_comment_up_before_posting_again() {
    let c = conv::setup().await;
    let (conv_id, _item) = ticketed(&c).await;
    c.edge.note_answers(&[504]);
    let id = note(&c, &conv_id, "refund approved").await;
    wait_mirror(&c, id, RESTING).await;
    let (state, _, unknown, error, _) = mirror_row(&c, id).await;
    let b = format!("{state:?} {unknown} {error:?}");
    assert_eq!(state.as_deref(), Some("pending"), "{b}");
    assert!(unknown, "{b}");
    assert_eq!(error.as_deref(), Some("delivery_unknown"), "{b}");
    sweep(&c, id).await;
    wait_mirror(&c, id, "mirror_state = 'sent'").await;
    let n = c.edge.notes();
    assert_eq!(n.len(), 2, "{n:?}");
    assert_eq!(n[0]["check_first"], false, "{n:?}");
    assert_eq!(n[1]["check_first"], true, "{n:?}");
    assert_eq!(n[0]["text"], n[1]["text"], "the same comment: {n:?}");
}

/// The edge refuses the note (422): never retried, shown as failed.
#[tokio::test]
async fn a_rejected_note_is_failed_and_shown() {
    let c = conv::setup().await;
    let (conv_id, item) = ticketed(&c).await;
    c.edge.note_answers(&[422]);
    let id = note(&c, &conv_id, "too long for the ticket").await;
    wait_mirror(&c, id, "mirror_state = 'failed'").await;
    let (state, attempts, _, error, ticket) = mirror_row(&c, id).await;
    let b = format!("{state:?} {attempts} {error:?} {ticket:?}");
    assert_eq!(error.as_deref(), Some("delivery_rejected"), "{b}");
    assert_eq!(attempts, 1, "{b}");
    assert_eq!(ticket, Some(format!("thread-{item}")), "{b}");
    assert_eq!(transcript_mirror(&c, &conv_id, id).await, "failed");
    // failed is final: a sweep sends nothing more
    note_mirror::sweep_once(&c.e.state).await.unwrap();
    assert_eq!(c.edge.notes().len(), 1);
}

/// A note written before its item's ticket exists waits (not an attempt) and mirrors once the ticket opens.
#[tokio::test]
async fn a_note_waits_for_its_ticket_then_mirrors() {
    let c = conv::setup().await;
    let (conv_id, _item) = ticketed(&c).await;
    let aside = ticket_aside(&c).await;
    let id = note(&c, &conv_id, "waiting for the ticket").await;
    wait_mirror(&c, id, RESTING).await;
    let (state, attempts, _, _, _) = mirror_row(&c, id).await;
    let b = format!("{state:?} {attempts}");
    assert_eq!(state.as_deref(), Some("pending"), "{b}");
    assert_eq!(attempts, 0, "looking for the ticket is not an attempt: {b}");
    assert!(c.edge.notes().is_empty(), "{:?}", c.edge.notes());
    ticket_back(&c, &aside).await;
    sweep(&c, id).await;
    wait_mirror(&c, id, "mirror_state = 'sent'").await;
    assert_eq!(c.edge.notes().len(), 1);
    assert_eq!(transcript_mirror(&c, &conv_id, id).await, "sent");
}

/// No ticket after `TICKET_WAIT`: nothing to mirror to, so the note is skipped.
#[tokio::test]
async fn a_note_whose_ticket_never_opens_is_skipped() {
    let c = conv::setup().await;
    let (conv_id, _item) = ticketed(&c).await;
    let _aside = ticket_aside(&c).await;
    let id = note(&c, &conv_id, "no ticket ever").await;
    wait_mirror(&c, id, RESTING).await;
    sqlx::query(
        "UPDATE conversation_message SET at_ms = at_ms - 16 * 60 * 1000 WHERE message_id = $1",
    )
    .bind(id)
    .execute(&c.e.owner)
    .await
    .unwrap();
    sweep(&c, id).await;
    let (state, _, _, error, _) = mirror_row(&c, id).await;
    let b = format!("{state:?} {error:?}");
    assert_eq!(state.as_deref(), Some("skipped"), "{b}");
    assert_eq!(error.as_deref(), Some("no_ticket"), "{b}");
    assert!(c.edge.notes().is_empty(), "{:?}", c.edge.notes());
    assert_eq!(transcript_mirror(&c, &conv_id, id).await, "skipped");
}

/// Two sweeps over one due note: the claim lets exactly one reach the edge.
#[tokio::test]
async fn two_sweeps_never_post_one_note_twice() {
    let c = conv::setup().await;
    let (conv_id, _item) = ticketed(&c).await;
    c.edge.note_answers(&[502]);
    let id = note(&c, &conv_id, "once only").await;
    wait_mirror(&c, id, RESTING).await;
    assert_eq!(c.edge.notes().len(), 1);
    force_due(&c, id).await;
    let (a, b) = tokio::join!(
        note_mirror::sweep_once(&c.e.state),
        note_mirror::sweep_once(&c.e.state)
    );
    let (a, b) = (a.unwrap(), b.unwrap());
    assert_eq!(
        a + b,
        1,
        "one sweep claimed the note, the other nothing: {a} {b}"
    );
    let n = c.edge.notes();
    assert_eq!(n.len(), 2, "{n:?}");
    let (state, attempts, _, _, _) = mirror_row(&c, id).await;
    let b = format!("{state:?} {attempts}");
    assert_eq!(state.as_deref(), Some("sent"), "{b}");
    assert_eq!(attempts, 2, "{b}");
}

/// Eight attempts used: the note is failed (`gave_up`), not rescheduled.
#[tokio::test]
async fn an_exhausted_note_is_failed_gave_up() {
    let c = conv::setup().await;
    let (conv_id, _item) = ticketed(&c).await;
    c.edge.note_answers(&[502]);
    let id = note(&c, &conv_id, "last chance").await;
    wait_mirror(&c, id, RESTING).await;
    sqlx::query("UPDATE conversation_message SET mirror_attempts = 7 WHERE message_id = $1")
        .bind(id)
        .execute(&c.e.owner)
        .await
        .unwrap();
    c.edge.note_answers(&[502]);
    sweep(&c, id).await;
    let (state, attempts, _, error, _) = mirror_row(&c, id).await;
    let b = format!("{state:?} {attempts} {error:?}");
    assert_eq!(state.as_deref(), Some("failed"), "{b}");
    assert_eq!(attempts, 8, "{b}");
    assert_eq!(error.as_deref(), Some("gave_up"), "{b}");
    assert_eq!(c.edge.notes().len(), 2);
    assert_eq!(transcript_mirror(&c, &conv_id, id).await, "failed");
}

/// A helpdesk binding but no open handover item (a customer conversation nobody asked a person for): not queued.
#[tokio::test]
async fn a_note_without_an_open_item_is_not_queued() {
    let c = conv::setup().await;
    helpdesk(&c).await;
    let (conv_id, _case) = c.customer_case("wc-1", "wc-1-1", "Hello").await;
    let id = note(&c, &conv_id, "no item yet").await;
    tokio::time::sleep(std::time::Duration::from_millis(500)).await;
    let b = format!("{:?}", mirror_row(&c, id).await);
    assert_eq!(mirror_row(&c, id).await.0, None, "{b}");
    assert!(c.edge.notes().is_empty(), "{:?}", c.edge.notes());
    assert_eq!(transcript_mirror(&c, &conv_id, id).await, Value::Null);
}

/// Web presence: the handover CRM card is a durable outbox row on the item. A mapped job queues it, the item's
/// request claims and tries it once, and a missing MCP client reschedules it with backoff (never loses it, never
/// fails the customer turn).
#[derive(sqlx::FromRow)]
struct CrmAttemptRow {
    crm_state: Option<String>,
    crm_attempts: i32,
    crm_error: Option<String>,
    crm_due_at: Option<chrono::DateTime<chrono::Utc>>,
    crm_claim: Option<Uuid>,
}

/// @verify=WSA-HO.1: a handover turn records one CRM card via crm_record_handover
#[tokio::test]
async fn a_mapped_handovers_crm_card_is_queued_and_retried() {
    let c = conv::setup().await;
    sqlx::query(
        "INSERT INTO conversation_export_target (tenant_id, job_id, conveyor_tenant_id) VALUES ($1, $2, $3)",
    )
    .bind(c.t)
    .bind(c.job)
    .bind(Uuid::new_v4())
    .execute(&c.e.owner)
    .await
    .unwrap();
    let (_, item) = queued(&c, "wc-crm").await;
    let mut seen = None;
    for _ in 0..common::DETACHED_POLLS {
        tokio::time::sleep(std::time::Duration::from_millis(25)).await;
        let row: CrmAttemptRow = sqlx::query_as(
            "SELECT crm_state, crm_attempts, crm_error, crm_due_at, crm_claim \
               FROM agent_handover_items WHERE id = $1",
        )
        .bind(&item)
        .fetch_one(&c.e.owner)
        .await
        .unwrap();
        // the claim bumps crm_attempts before the MCP call returns; wait for the attempt's outcome (claim
        // released) so this cannot race the write that records crm_error and the backoff due time
        if row.crm_attempts >= 1 && row.crm_claim.is_none() {
            seen = Some((
                row.crm_state,
                row.crm_attempts,
                row.crm_error,
                row.crm_due_at,
            ));
            break;
        }
    }
    let (state, attempts, error, due) = seen.expect("the handover CRM outbox attempted the card");
    assert_eq!(state.as_deref(), Some("pending"));
    assert_eq!(attempts, 1);
    assert_eq!(error.as_deref(), Some("mcp_unavailable"));
    assert!(due.is_some(), "rescheduled with backoff");
    // an unmapped job never queues a CRM card at all
    let c2 = conv::setup().await;
    let (_, item2) = queued(&c2, "wc-unmapped").await;
    tokio::time::sleep(std::time::Duration::from_millis(300)).await;
    let state2: Option<String> =
        sqlx::query_scalar("SELECT crm_state FROM agent_handover_items WHERE id = $1")
            .bind(&item2)
            .fetch_one(&c2.e.owner)
            .await
            .unwrap();
    assert_eq!(state2, None);
}

/// @verify=CHAT-ETA-2: a handover outside opening hours
/// @verify=CHAT-ETA-1: no opening hours are set
/// CHAT-ETA-1 / CHAT-ETA-2: a handover notice names a reply time only when the job has opening hours, is open now and
/// stays open that long; with no hours set, or closed, it names none.
#[tokio::test]
async fn a_reply_time_is_promised_only_within_opening_hours() {
    let c = conv::setup().await;
    assert_eq!(eta(&c).await, None, "no policy");
    sqlx::query(
        "INSERT INTO handover_policy (tenant_id, job_id, targets, hours, updated_by) \
         VALUES ($1, $2, $3, NULL, 'test')",
    )
    .bind(c.t)
    .bind(c.job)
    .bind(json!({
        "high": {"first_response_min": 10, "resolve_min": 60},
        "normal": {"first_response_min": 30, "resolve_min": 120},
        "low": {"first_response_min": 60, "resolve_min": 240}
    }))
    .execute(&c.e.owner)
    .await
    .unwrap();
    assert_eq!(
        eta(&c).await,
        None,
        "a target, but nobody said when people are there"
    );
    let all = json!([{"from": "00:00", "to": "24:00"}]);
    set_hours(
        &c,
        json!({"mon": all, "tue": all, "wed": all, "thu": all, "fri": all, "sat": all, "sun": all}),
    )
    .await;
    assert_eq!(eta(&c).await, Some(30), "open, and still open then");
    // open only the day after tomorrow: closed now, also when the day turns during the test
    let day = chrono::Datelike::weekday(&chrono::Utc::now()).num_days_from_monday() as usize;
    let open = ["mon", "tue", "wed", "thu", "fri", "sat", "sun"][(day + 2) % 7];
    let mut weekly = serde_json::Map::new();
    weekly.insert(open.to_string(), json!([{"from": "09:00", "to": "17:00"}]));
    set_hours(&c, weekly.into()).await;
    assert_eq!(eta(&c).await, None, "closed");
    // a person is asked for while closed: the visitor reads when a colleague answers, the transcript says the same
    let (s, b) = c
        .inbound("wc-closed", "wc-closed-1", "Can I speak to a real person?")
        .await;
    assert_eq!(s, StatusCode::OK, "{b}");
    assert_eq!(b["status"], "queued", "{b}");
    assert_eq!(b.get("eta_minutes"), None, "{b}");
    let text = b["text"].as_str().unwrap();
    assert!(
        text.starts_with("We're closed right now; a colleague will reply after ")
            && text.contains("09:00 (UTC)"),
        "{text}"
    );
    let stored: String = sqlx::query_scalar(
        "SELECT text FROM conversation_message WHERE tenant_id = $1 AND author = $2",
    )
    .bind(c.t)
    .bind(handover::NOTICE_AUTHOR)
    .fetch_one(&c.e.owner)
    .await
    .unwrap();
    assert_eq!(stored, text);
}

/// Live 2026-12-31 (merqi.nl): the visitor asked in Dutch "Kan ik met iemand spreken?" in an English web chat
/// session (the session locale is the page/Accept-Language language) and the handover notice came back in English
/// ("I've passed this conversation to a colleague, who will reply here."). The notice now speaks the visitor's
/// message language when the job serves it (B6's answer, else detection), the session locale as the fallback.
#[tokio::test]
async fn the_handover_notice_speaks_the_visitors_message_language() {
    let c = conv::setup().await;
    let languages: Vec<String> = ["en", "nl", "fr", "de", "es", "pl", "ar", "he"]
        .into_iter()
        .map(str::to_string)
        .collect();
    sqlx::query("UPDATE jobs SET languages = $2 WHERE id = $1")
        .bind(c.job)
        .bind(languages)
        .execute(&c.e.owner)
        .await
        .unwrap();
    // the first inbound opens the web chat session: its locale is the job's primary served language, English
    let (s, b) = c
        .inbound("wc-nl", "wc-nl-1", "Kan ik met iemand spreken?")
        .await;
    assert_eq!(s, StatusCode::OK, "{b}");
    assert_eq!(b["status"], "queued", "{b}");
    assert_eq!(b["notice"], true, "{b}");
    let nl = "Ik heb dit gesprek doorgegeven aan een collega, die hier antwoordt.";
    assert_eq!(b["text"], nl, "{b}");
    let id = b["conversation_id"].as_str().unwrap().to_string();
    let session_locale: Option<String> =
        sqlx::query_scalar("SELECT locale FROM web_chat_session WHERE conversation_id = $1")
            .bind(&id)
            .fetch_one(&c.e.owner)
            .await
            .unwrap();
    assert_eq!(
        session_locale.as_deref(),
        Some("en"),
        "the session locale stays English; the message language decides the notice"
    );
    // the transcript shows the same text the customer saw
    let (s, t) = c
        .get(&format!("/api/jobs/j1/conversations/{id}"), "u-obs")
        .await;
    assert_eq!(s, StatusCode::OK, "{t}");
    assert!(
        t["messages"]
            .as_array()
            .unwrap()
            .iter()
            .any(|m| m["author"] == handover::NOTICE_AUTHOR && m["text"] == nl),
        "{t}"
    );
    // an English message in the same job still gets the English notice
    let (s, b) = c
        .inbound("wc-en", "wc-en-1", "Can I speak to a real person?")
        .await;
    assert_eq!(s, StatusCode::OK, "{b}");
    assert_eq!(
        b["text"], "I've passed this conversation to a colleague, who will reply here.",
        "{b}"
    );
}

/// The draft reply time of a normal item of j1.
async fn eta(c: &conv::Ctx) -> Option<u32> {
    let job = agent_api::design::JobRef {
        id: c.job,
        key: "j1".into(),
    };
    let mut tx = store::begin_job(&c.e.state.db, c.t, c.job).await.unwrap();
    let of = agent_api::design::DesignOf::Draft;
    let m = handover::eta_minutes_for(&mut tx, &job, &of, "normal")
        .await
        .unwrap();
    tx.commit().await.unwrap();
    m
}

/// Set j1's opening hours (UTC).
async fn set_hours(c: &conv::Ctx, weekly: serde_json::Value) {
    sqlx::query("UPDATE handover_policy SET hours = $3 WHERE tenant_id = $1 AND job_id = $2")
        .bind(c.t)
        .bind(c.job)
        .bind(
            json!({"timezone": "UTC", "weekly": weekly, "use_tenant_calendar": false,
                     "out_of_hours": "queue"}),
        )
        .execute(&c.e.owner)
        .await
        .unwrap();
}

/// Everything the fake MCP builtin surface saw: `(tool name, arguments)` of each `tools/call`.
type McpCalls = std::sync::Arc<std::sync::Mutex<Vec<(String, Value)>>>;

/// A minimal streamable-HTTP MCP server for the builtin surface: answers `server/discover`, `tools/list`
/// (empty, so no schema validation) and records each `tools/call` name and arguments.
async fn fake_mcp(calls: McpCalls) -> String {
    use axum::http::{HeaderMap, Method, StatusCode};
    use axum::response::IntoResponse;
    let app = axum::Router::new().route(
        "/mcp",
        axum::routing::any(move |method: Method, headers: HeaderMap, body: String| {
            let calls = calls.clone();
            async move {
                if method != Method::POST {
                    return StatusCode::METHOD_NOT_ALLOWED.into_response();
                }
                let req: Value = serde_json::from_str(&body).unwrap_or(Value::Null);
                let m = req["method"].as_str().unwrap_or("").to_string();
                let id = req["id"].clone();
                if m == "tools/call" {
                    calls.lock().unwrap().push((
                        req["params"]["name"].as_str().unwrap_or("").to_string(),
                        req["params"]["arguments"].clone(),
                    ));
                }
                let reply = match m.as_str() {
                    "server/discover" => json!({"jsonrpc": "2.0", "id": id, "result": {
                        "resultType": "complete", "supportedVersions": ["2026-07-28"], "ttlMs": 0, "cacheScope": "private",
                        "capabilities": {"tools": {}},
                        "_meta": {"io.modelcontextprotocol/serverInfo": {"name": "stub", "version": "0"}}}}),
                    "tools/list" => json!({"jsonrpc": "2.0", "id": id, "result": {"tools": []}}),
                    "tools/call" => json!({"jsonrpc": "2.0", "id": id, "result": {
                        "content": [{"type": "text", "text": "{\"ok\":true}"}], "isError": false}}),
                    _ => return StatusCode::ACCEPTED.into_response(),
                };
                let mut resp = axum::Json(reply).into_response();
                if m == "server/discover" {
                    let tenant = headers
                        .get(agent_api::mcp_client::client::TENANT_HEADER)
                        .and_then(|v| v.to_str().ok())
                        .unwrap_or("none");
                    let licence = tenant.strip_prefix("Bearer ").unwrap_or("none");
                    resp.headers_mut()
                        .insert("mcp-session-id", format!("sess-{licence}").parse().unwrap());
                }
                resp
            }
        }),
    );
    let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = l.local_addr().unwrap();
    tokio::spawn(async move {
        axum::serve(l, app).await.unwrap();
    });
    format!("http://{addr}/mcp")
}

/// @verify=WSA-HO.1: a handover turn records one CRM card via crm_record_handover
/// @verify=WSA-ROUTE.1: commercial and handover wording take the right path
/// WSA-HO.1: a public webchat turn that asks for a person on a job mapped in `conversation_export_target`
/// queues one handover item, and the handover sink calls the MCP builtin `crm_record_handover` once with the
/// handover id, reason, visitor facts, a transcript excerpt and the session attribution — one CRM card, no
/// other tool call (no helpdesk path). The outbox row ends `sent`.
#[tokio::test]
async fn a_handover_turn_records_one_crm_card_through_the_mcp_sink() {
    let calls: McpCalls = Default::default();
    let url = fake_mcp(calls.clone()).await;
    let c = conv::setup_with(|v| {
        v.insert("MCP_URL".into(), url.clone());
    })
    .await;
    common::minter::grant_shared(c.t, "agent", "lic-agent-builtin-test");
    sqlx::query(
        "INSERT INTO conversation_export_target (tenant_id, job_id, conveyor_tenant_id) VALUES ($1, $2, $3)",
    )
    .bind(c.t)
    .bind(c.job)
    .bind(Uuid::new_v4())
    .execute(&c.e.owner)
    .await
    .unwrap();
    // the visitor opened a session with a landing page and referrer on the site's origin
    let ip = hex::encode(<sha2::Sha256 as sha2::Digest>::digest(b"wsa-ho-1"));
    let (s, b) = c
        .internal(
            "/api/internal/channel/webchat/sessions",
            json!({
                "binding_id": c.wc, "widget_key": "wk_test",
                "origin": "https://chat.nonagentic.ai", "ip_hash": ip,
                "page_url": "https://chat.nonagentic.ai/pricing?utm_source=newsletter&utm_medium=email&utm_campaign=launch&utm_term=crm&utm_content=hero",
                "referrer": "https://search.example/",
            }),
        )
        .await;
    assert_eq!(s, StatusCode::CREATED, "{b}");
    let sid = b["session_id"].as_str().expect("session_id").to_string();
    let tok = b["session_token"]
        .as_str()
        .expect("session_token")
        .to_string();
    c.sessions
        .lock()
        .unwrap()
        .insert("wc-ho".to_string(), (sid, tok, ip));

    let (s, b) = c
        .inbound("wc-ho", "wc-ho-1", "Can I speak to a real person please?")
        .await;
    assert_eq!(s, StatusCode::OK, "{b}");
    assert_eq!(b["status"], "queued", "{b}");
    let item = b["item_id"].as_str().expect("handover item id").to_string();
    let conv_id = b["conversation_id"]
        .as_str()
        .expect("conversation id")
        .to_string();

    // wait for the CRM outbox attempt to finish
    let mut state = None;
    for _ in 0..common::DETACHED_POLLS {
        tokio::time::sleep(std::time::Duration::from_millis(25)).await;
        let row: Option<String> =
            sqlx::query_scalar("SELECT crm_state FROM agent_handover_items WHERE id = $1")
                .bind(&item)
                .fetch_one(&c.e.owner)
                .await
                .unwrap();
        if matches!(row.as_deref(), Some("sent") | Some("failed")) {
            state = row;
            break;
        }
    }
    assert_eq!(
        state.as_deref(),
        Some("sent"),
        "the CRM card was recorded through the MCP builtin"
    );
    // exactly one handover item for the conversation, reason customer_asked
    let items: Vec<(String, String)> = sqlx::query_as(
        "SELECT id, reason FROM agent_handover_items WHERE tenant_id = $1 AND conversation_id = $2",
    )
    .bind(c.t)
    .bind(&conv_id)
    .fetch_all(&c.e.owner)
    .await
    .unwrap();
    assert_eq!(items, vec![(item.clone(), "customer_asked".to_string())]);

    let seen = calls.lock().unwrap().clone();
    assert_eq!(
        seen.len(),
        1,
        "one CRM tool call and nothing else (no helpdesk path): {seen:?}"
    );
    let (tool, args) = &seen[0];
    assert_eq!(tool, "crm_record_handover");
    assert_eq!(args["conversation_id"], conv_id.as_str());
    assert_eq!(args["handover_id"], item.as_str());
    assert_eq!(args["reason"], "customer_asked");
    assert_eq!(args["name"], "Femke");
    let summary = args["summary"].as_str().expect("transcript excerpt");
    assert!(summary.contains("real person"), "{summary}");
    assert_eq!(args["origin"], "https://chat.nonagentic.ai");
    assert_eq!(args["landing_page"], "https://chat.nonagentic.ai/pricing");
    assert_eq!(args["referrer"], "https://search.example/");
    assert_eq!(args["utm_source"], "newsletter");
    assert_eq!(args["utm_medium"], "email");
    assert_eq!(args["utm_campaign"], "launch");
    assert_eq!(args["utm_term"], "crm");
    assert_eq!(args["utm_content"], "hero");
}

/// @verify=WSA-ROUTE.1: commercial and handover wording take the right path
/// WSA-ROUTE.1: the routing boundary between commercial wording and a request for a person. An ordinary
/// commercial enquiry on a live website job is a runtime turn — no handover item is queued — while explicit
/// wording that asks for a person queues exactly one handover (reason customer_asked) on the same job.
#[tokio::test]
async fn commercial_wording_does_not_hand_over_and_handover_wording_does() {
    use agent_api::turn::TURN_FAILED;
    let c = conv::setup_runtime(crate::redis_env::api_vars("wsa-route").await).await;
    let commercial = "I would like to hire you for a project. Can you send me a quote?";
    assert!(
        !agent_api::conversations::human::asks_for_person(commercial),
        "commercial wording is not a request for a person"
    );
    let (s, b) = c.inbound("wc-commerce", "m-commerce-1", commercial).await;
    assert_eq!(s, StatusCode::OK, "{b}");
    assert_eq!(
        b["status"], "answered",
        "a commercial enquiry is a runtime turn, not a handover: {b}"
    );
    assert_eq!(b["text"], TURN_FAILED, "{b}");
    let items: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM agent_handover_items WHERE tenant_id = $1 AND conversation_id = $2",
    )
    .bind(c.t)
    .bind(b["conversation_id"].as_str().unwrap())
    .fetch_one(&c.e.owner)
    .await
    .unwrap();
    assert_eq!(items, 0, "no handover for a commercial enquiry");

    let (s, b) = c
        .inbound(
            "wc-human",
            "m-human-1",
            "Can I speak to a real person please?",
        )
        .await;
    assert_eq!(s, StatusCode::OK, "{b}");
    assert_eq!(b["status"], "queued", "{b}");
    let conv_id = b["conversation_id"].as_str().unwrap();
    let items: Vec<(String, String)> = sqlx::query_as(
        "SELECT id, reason FROM agent_handover_items WHERE tenant_id = $1 AND conversation_id = $2",
    )
    .bind(c.t)
    .bind(conv_id)
    .fetch_all(&c.e.owner)
    .await
    .unwrap();
    assert_eq!(
        items.len(),
        1,
        "one handover for the request for a person: {items:?}"
    );
    assert_eq!(items[0].0, b["item_id"].as_str().unwrap());
    assert_eq!(items[0].1, "customer_asked");
}

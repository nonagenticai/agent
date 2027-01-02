//! B12 internal door agent-edge → agent-api (crate::conversations::internal): the `EdgeKey` gate (503 without the
//! key, 401 on a mismatch), the cross-tenant binding list with opened credentials, the worker-thread staff door
//! (member resolved by email, 403 `not_staff`), the web chat reconnect read, and the web chat customer stream an edge replica proxies (crate::conversations::webchat_stream). Every
//! call names its binding; agent-api checks the row. SW T5: a worker-thread reply is the workspace's Take and Send
//! (the owner record shows it; a colleague's conversation is 409 `owner_changed`; a closed item's thread is 409
//! `closed`), and the inbound "talk to a person" queues in the commands' lock order. Real Postgres 18.
use crate::common;
use crate::redis_env;

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use agent_api::channels::bindings::Binding;
use agent_api::channels::core::{CoreLink, InternalKey};
use agent_api::channels::webchat::{self, WebChat, WebChatConfig};
use agent_api::channels::{ChannelKind, EdgeState, Registry, Side, router};
use agent_api::conversations::edge_link::DeliverKind;
use agent_api::conversations::ownership::{self, Owner};
use agent_api::conversations::{staff, store};
use agent_api::interaction::{Scope, Unconfigured};
use axum::body::Body;
use axum::http::{HeaderMap, Request, StatusCode};
use common::conv::{self, Ctx, EDGE_KEY, code};
use common::send;
use http_body_util::BodyExt;
use serde_json::{Value, json};
use tower::ServiceExt;
use uuid::Uuid;

const CRED: &str = "123456789:test-not-a-real-bot-token-000000";
const WEBHOOK: &str = "test-webhook-secret-0001";

fn get_with(path: &str, auth: Option<&str>) -> Request<Body> {
    let mut b = Request::get(path);
    if let Some(a) = auth {
        b = b.header("authorization", a);
    }
    b.body(Body::empty()).unwrap()
}

#[tokio::test]
async fn the_door_is_key_gated() {
    let off = common::env().await;
    let (s, b) = send(
        &off.app,
        get_with(
            "/api/internal/channel/bindings",
            Some(&format!("Bearer {EDGE_KEY}")),
        ),
    )
    .await;
    assert_eq!(
        (s, conv::code(&b)),
        (StatusCode::SERVICE_UNAVAILABLE, "edge_not_configured")
    );
    let c = conv::setup().await;
    for auth in [None, Some("Bearer nope"), Some(EDGE_KEY)] {
        let (s, b) = send(&c.e.app, get_with("/api/internal/channel/bindings", auth)).await;
        assert_eq!(s, StatusCode::UNAUTHORIZED, "{auth:?}: {b}");
    }
    let (s, b) = send(
        &c.e.app,
        get_with(
            "/api/internal/channel/bindings",
            Some(&format!("Bearer {EDGE_KEY}")),
        ),
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{b}");
    // a person's token is not the edge key
    let (s, _) = send(
        &c.e.app,
        common::json(
            "POST",
            "/api/internal/channel/inbound",
            Some(&common::person("u-admin", &[])),
            json!({}),
        ),
    )
    .await;
    assert_eq!(s, StatusCode::UNAUTHORIZED);
}

/// `AGENT_INTERNAL_PUBLIC=false` (the hardening step after the edge calls `AGENT_INTERNAL_BIND`): the public
/// listener answers 404 for the seam, while the internal listener still mounts it (key-gated: 503 here because the
/// test edge has no key configured).
#[tokio::test]
async fn the_internal_seam_leaves_the_public_listener_when_served_internally() {
    let env = common::env().await;
    let public = agent_api::router_with(env.state.clone(), false);
    let (s, b) = send(
        &public,
        get_with(
            "/api/internal/channel/bindings",
            Some(&format!("Bearer {EDGE_KEY}")),
        ),
    )
    .await;
    assert_eq!((s, conv::code(&b)), (StatusCode::NOT_FOUND, "not_found"));
    let internal = agent_api::internal_router(env.state.clone());
    let (s, b) = send(
        &internal,
        get_with(
            "/api/internal/channel/bindings",
            Some(&format!("Bearer {EDGE_KEY}")),
        ),
    )
    .await;
    assert_eq!(
        (s, conv::code(&b)),
        (StatusCode::SERVICE_UNAVAILABLE, "edge_not_configured")
    );
    // the publish trigger stays on the PUBLIC listener by design: an out-of-cluster deploy pipeline reaches it
    // through the gateway's /api/internal/knowledge/ route with its own key
    let resync = || {
        common::json(
            "POST",
            "/api/internal/knowledge/sources/00000000-0000-0000-0000-000000000000/resync",
            None,
            json!({}),
        )
    };
    let (s, _) = send(&public, resync()).await;
    assert_ne!(
        s,
        StatusCode::NOT_FOUND,
        "resync stays mounted on the public listener"
    );
    let (s, _) = send(&internal, resync()).await;
    assert_ne!(s, StatusCode::NOT_FOUND, "the resync route is mounted");
}

/// Create a binding as u-int in `job`: its JSON.
async fn create(c: &Ctx, job: &str, sub: &str, body: Value) -> Value {
    let (s, b) = c
        .call(
            "POST",
            &format!("/api/jobs/{job}/channel-bindings"),
            sub,
            body,
        )
        .await;
    assert_eq!(s, StatusCode::CREATED, "{b}");
    // D130: a customer binding starts in the test env; this file's traffic runs the live path
    c.go_live().await;
    b
}

#[tokio::test]
async fn a_telegram_binding_is_served_to_the_edge_with_its_opened_credential() {
    let c = conv::setup().await;
    let b = create(
        &c,
        "j1",
        "u-int",
        json!({"kind": "telegram", "side": "customer", "label": "Bot",
               "credential": {"bot_token": CRED, "webhook_secret": WEBHOOK}}),
    )
    .await;
    assert_eq!(
        b["verified"], true,
        "holding the bot token proves the account"
    );
    let (_, l) = c.internal_get("/api/internal/channel/bindings").await;
    let tg = l["bindings"]
        .as_array()
        .unwrap()
        .iter()
        .find(|x| x["external_id"] == "123456789")
        .unwrap()
        .clone();
    assert_eq!(tg["tenant"], c.t.to_string());
    assert_eq!(tg["job_key"], "j1");
    assert_eq!(tg["credential"]["bot_token"], CRED);
}

/// A verified helpdesk worker binding, then a conversation that asked for a person (worker thread `thread-HO-1`).
async fn worker_thread(c: &Ctx) -> Uuid {
    let b = create(
        c,
        "j1",
        "u-int",
        json!({"kind": "helpdesk", "side": "worker", "external_id": "helpdesk.test#support", "label": "Ops",
               "settings": {"base_url": "https://helpdesk.example", "service_user": "bot@helpdesk.example"},
               "credential": {"api_key": "key-test", "api_secret": "secret-test",
                              "webhook_secret": "wh-secret-test-0123456789"}}),
    )
    .await;
    c.verify_all().await;
    let (_, r) = c.inbound("wc-1", "m1", "I want a real person").await;
    assert_eq!(r["item_id"], "HO-1", "{r}");
    wait_worker_ref(c).await;
    Uuid::parse_str(b["id"].as_str().unwrap()).unwrap()
}

/// A verified Telegram worker binding, then a conversation that asked for a person (worker thread `thread-HO-1`).
async fn telegram_worker_thread(c: &Ctx) -> Uuid {
    let (s, b) = c
        .call(
            "POST",
            "/api/jobs/j1/channel-bindings",
            "u-int",
            json!({
                "kind": "telegram", "side": "worker", "label": "Staff topics",
                "settings": {"chat_id": -1004368404922_i64,
                             "staff": {"7619636015": "agent@alpha.example"}},
                "credential": {"bot_token": CRED, "webhook_secret": WEBHOOK},
            }),
        )
        .await;
    assert_eq!(s, StatusCode::CREATED, "{b}");
    c.verify_all().await;
    let (_, r) = c.inbound("wc-1", "m1", "I want a real person").await;
    assert_eq!(r["item_id"], "HO-1", "{r}");
    wait_worker_ref(c).await;
    Uuid::parse_str(b["id"].as_str().unwrap()).unwrap()
}

/// The worker notify runs off the inbound request (spawned): wait until its thread ref is stored.
async fn wait_worker_ref(c: &Ctx) {
    for _ in 0..common::DETACHED_POLLS {
        let refs = c
            .texts("SELECT external_id FROM channel_conversation_refs WHERE side = 'worker'")
            .await;
        if !refs.is_empty() {
            return;
        }
        tokio::time::sleep(std::time::Duration::from_millis(25)).await;
    }
    panic!("the worker channels were not notified");
}

/// Issue #275: the edge asks core which worker binding a staff thread belongs to (one bot, several jobs in one
/// supergroup). The worker ref stores the opening binding id; an unknown thread is 404 `thread_not_found`.
#[tokio::test]
async fn worker_binding_is_resolved_from_the_worker_thread_ref() {
    let c = conv::setup().await;
    let w = worker_thread(&c).await;
    let (s, b) = c
        .internal_get("/api/internal/channel/worker-binding?channel=helpdesk&thread=thread-HO-1")
        .await;
    assert_eq!(s, StatusCode::OK, "{b}");
    assert_eq!(b["tenant"], c.t.to_string());
    assert_eq!(b["job_id"], c.job.to_string());
    assert_eq!(b["binding_id"], w.to_string());
    // the channel is part of the key
    let (s, b) = c
        .internal_get("/api/internal/channel/worker-binding?channel=telegram&thread=thread-HO-1")
        .await;
    assert_eq!((s, code(&b)), (StatusCode::NOT_FOUND, "thread_not_found"));
    let (s, b) = c
        .internal_get("/api/internal/channel/worker-binding?channel=helpdesk&thread=nope")
        .await;
    assert_eq!((s, code(&b)), (StatusCode::NOT_FOUND, "thread_not_found"));
    // an empty channel or thread is 422, never a scan
    for path in [
        "/api/internal/channel/worker-binding?channel=&thread=x",
        "/api/internal/channel/worker-binding?channel=helpdesk&thread=",
    ] {
        let (s, b) = c.internal_get(path).await;
        assert_eq!(
            (s, code(&b)),
            (StatusCode::UNPROCESSABLE_ENTITY, "invalid_input"),
            "{path}"
        );
    }
}

fn staff(c: &Ctx, binding: Uuid, email: Option<&str>, thread: &str, msg: &str) -> Value {
    json!({
        "tenant": c.t, "job_id": c.job, "binding_id": binding,
        "kind": "helpdesk", "thread": {"channel": "helpdesk", "id": thread, "route": {}},
        "staff": {"email": email, "external_id": "U1", "name": "Anna"},
        "message_id": msg, "text": "Hi, this is Anna from support.",
    })
}

/// One staff command in a Telegram worker thread (issue #303): no reply text, the typed command instead.
fn telegram_command(
    c: &Ctx,
    binding: Uuid,
    email: Option<&str>,
    thread: &str,
    command: &str,
    msg: &str,
) -> Value {
    json!({
        "tenant": c.t, "job_id": c.job, "binding_id": binding, "kind": "telegram",
        "thread": {"channel": "telegram", "id": thread, "route": {}},
        "staff": {"email": email, "external_id": "7619636015", "name": "Anna"},
        "message_id": msg, "text": "", "command": command,
    })
}

#[tokio::test]
async fn a_worker_reply_is_replyhandover() {
    let c = conv::setup().await;
    let w = worker_thread(&c).await;
    let door = "/api/internal/channel/staff";
    let (s, b) = c
        .internal(
            door,
            staff(&c, w, Some("obs@alpha.example"), "thread-HO-1", "s0"),
        )
        .await;
    assert_eq!((s, code(&b)), (StatusCode::FORBIDDEN, "not_staff"));
    let (s, b) = c
        .internal(door, staff(&c, w, None, "thread-HO-1", "s0"))
        .await;
    assert_eq!((s, code(&b)), (StatusCode::FORBIDDEN, "not_staff"));
    let (s, b) = c
        .internal(
            door,
            staff(&c, w, Some("agent@alpha.example"), "thread-nope", "s0"),
        )
        .await;
    assert_eq!((s, code(&b)), (StatusCode::NOT_FOUND, "thread_not_found"));
    // the customer binding is not a worker binding; an unknown id is no binding
    for bad in [c.wc, Uuid::new_v4()] {
        let (s, b) = c
            .internal(
                door,
                staff(&c, bad, Some("agent@alpha.example"), "thread-HO-1", "s0"),
            )
            .await;
        assert_eq!((s, code(&b)), (StatusCode::NOT_FOUND, "binding_not_found"));
    }
    let (s, b) = c
        .internal(
            door,
            staff(&c, w, Some("AGENT@alpha.example"), "thread-HO-1", "s1"),
        )
        .await;
    assert_eq!(s, StatusCode::OK, "{b}");
    assert_eq!(b, json!({"status": "delivered", "item_id": "HO-1"}));
    let (_, q) = c.get("/api/jobs/j1/handover", "u-obs").await;
    let h = &q["items"][0];
    assert_eq!(
        (h["assignee"].as_str(), h["state"].as_str()),
        (Some("u-agent"), Some("waiting_customer"))
    );
    assert_eq!(c.edge.delivered().len(), 1);
    // a retry of a delivered worker message is stored once and not delivered again
    let (s, b) = c
        .internal(
            door,
            staff(&c, w, Some("agent@alpha.example"), "thread-HO-1", "s1"),
        )
        .await;
    assert_eq!((s, b["status"].as_str()), (StatusCode::OK, Some("stored")));
    assert_eq!(c.edge.delivered().len(), 1);
    let (s, b) = c
        .internal(
            door,
            staff(&c, w, Some("agent2@alpha.example"), "thread-HO-1", "s2"),
        )
        .await;
    // SW T5: the reply is the workspace's Take first; the conversation is u-agent's
    assert_eq!((s, code(&b)), (StatusCode::CONFLICT, "owner_changed"));
    assert_eq!(b["error"]["owner"]["owner"], "user:u-agent", "{b}");
}

const STAFF_DOOR: &str = "/api/internal/channel/staff";

/// `ownership::current` of `conversation_id` in j1's scope (what the workspace shows).
async fn owner_of(c: &Ctx, conversation_id: &str) -> ownership::OwnerState {
    let mut tx = store::begin_job(&c.e.state.db, c.t, c.job).await.unwrap();
    let s = ownership::current(&mut tx, conversation_id).await.unwrap();
    tx.commit().await.unwrap();
    s
}

/// The Take lines (`system` / `owner`) of `conversation_id`.
async fn owner_lines(c: &Ctx, conversation_id: &str) -> Vec<String> {
    c.texts(&format!(
        "SELECT text FROM conversation_message WHERE conversation_id = '{conversation_id}' \
           AND role = 'system' AND author = 'owner' ORDER BY at_ms, message_id"
    ))
    .await
}

/// Wait until the worker thread of item `item` is stored (the notify runs off the request).
async fn wait_thread(c: &Ctx, item: &str) {
    for _ in 0..common::DETACHED_POLLS {
        let refs = c
            .texts(&format!(
                "SELECT external_id FROM channel_conversation_refs WHERE side = 'worker' AND item_id = '{item}'"
            ))
            .await;
        if !refs.is_empty() {
            return;
        }
        tokio::time::sleep(std::time::Duration::from_millis(25)).await;
    }
    panic!("no worker thread for {item}");
}

#[tokio::test]
async fn helpdesk_reply_takes_queued_item_and_shows_in_workspace_owner() {
    let c = conv::setup().await;
    let w = worker_thread(&c).await;
    let conv_id = c.conversation_of("HO-1").await;
    assert_eq!(owner_of(&c, &conv_id).await.owner, Owner::Queue);
    let (s, b) = c
        .internal(
            STAFF_DOOR,
            staff(&c, w, Some("agent@alpha.example"), "thread-HO-1", "s1"),
        )
        .await;
    assert_eq!(s, StatusCode::OK, "{b}");
    assert_eq!(b, json!({"status": "delivered", "item_id": "HO-1"}));
    // the workspace's owner record: the staff member the email maps to, by name
    let o = owner_of(&c, &conv_id).await;
    assert_eq!(o.owner, Owner::User("u-agent".into()));
    assert_eq!(o.name.as_deref(), Some("u-agent"));
    let h = c.item("HO-1").await;
    assert_eq!(
        (h["assignee"].as_str(), h["state"].as_str()),
        (Some("u-agent"), Some("waiting_customer"))
    );
    assert_eq!(
        owner_lines(&c, &conv_id).await,
        ["u-agent took this conversation"]
    );
    assert_eq!(
        c.texts(&format!(
            "SELECT author FROM conversation_message WHERE conversation_id = '{conv_id}' AND role = 'staff'"
        ))
        .await,
        ["u-agent"]
    );
    // the same commands as the workspace: a Take, then a staff reply
    let audit: Vec<String> = sqlx::query_scalar(
        "SELECT action FROM audit_event \
          WHERE action IN ('conversation.take', 'conversation.staff_reply', 'handover.assign', 'handover.reply') \
          ORDER BY id",
    )
    .fetch_all(&c.e.owner)
    .await
    .unwrap();
    assert_eq!(audit, ["conversation.take", "conversation.staff_reply"]);
    // a second reply from the owner changes no owner: no second Take line
    let (s, b) = c
        .internal(
            STAFF_DOOR,
            staff(&c, w, Some("agent@alpha.example"), "thread-HO-1", "s2"),
        )
        .await;
    assert_eq!(s, StatusCode::OK, "{b}");
    assert_eq!(owner_lines(&c, &conv_id).await.len(), 1);
    // the reverse: the owner hands it back in the workspace; the agent owns the conversation again
    let (s, b) = c.hand_back(&conv_id, "u-agent", "Over to you").await;
    assert_eq!(s, StatusCode::OK, "{b}");
    assert_eq!(owner_of(&c, &conv_id).await.owner, Owner::Agent);
}

#[tokio::test]
async fn helpdesk_reply_on_other_persons_conversation_is_refused() {
    let c = conv::setup().await;
    let w = worker_thread(&c).await;
    let conv_id = c.conversation_of("HO-1").await;
    // u-agent2 took it in the workspace
    let (s, b) = c.take(&conv_id, "u-agent2", "queue").await;
    assert_eq!(s, StatusCode::OK, "{b}");
    let (s, b) = c
        .internal(
            STAFF_DOOR,
            staff(&c, w, Some("agent@alpha.example"), "thread-HO-1", "s1"),
        )
        .await;
    assert_eq!(
        (s, code(&b)),
        (StatusCode::CONFLICT, "owner_changed"),
        "{b}"
    );
    assert_eq!(b["error"]["owner"]["owner"], "user:u-agent2", "{b}");
    assert_eq!(b["error"]["owner"]["name"], "u-agent2", "{b}");
    // nothing sent, nothing stored, the owner unchanged; the edge tells the thread (workers::OWNED_ELSEWHERE)
    assert!(c.edge.delivered().is_empty());
    assert_eq!(
        c.texts(&format!(
            "SELECT count(*)::text FROM conversation_message WHERE conversation_id = '{conv_id}' AND role = 'staff'"
        ))
        .await,
        ["0"]
    );
    assert_eq!(
        owner_of(&c, &conv_id).await.owner,
        Owner::User("u-agent2".into())
    );
    assert_eq!(
        agent_api::channels::workers::confirmation(&Err(
            agent_api::channels::core::CoreError::Code(code(&b).to_string())
        )),
        Some(agent_api::channels::workers::OWNED_ELSEWHERE)
    );
    // the owner's own reply from the thread goes through: theirs already, no second Take line
    let (s, b) = c
        .internal(
            STAFF_DOOR,
            staff(&c, w, Some("agent2@alpha.example"), "thread-HO-1", "s2"),
        )
        .await;
    assert_eq!(s, StatusCode::OK, "{b}");
    assert_eq!(b["status"], "delivered", "{b}");
    assert_eq!(
        owner_lines(&c, &conv_id).await,
        ["u-agent2 took this conversation"]
    );
}

/// A reply in an old ticket's thread never acts on a newer case of the same conversation: 409 `closed`.
#[tokio::test]
async fn a_reply_in_a_closed_items_thread_is_refused() {
    let c = conv::setup().await;
    let w = worker_thread(&c).await;
    let conv_id = c.conversation_of("HO-1").await;
    let (s, b) = c.take(&conv_id, "u-agent", "queue").await;
    assert_eq!(s, StatusCode::OK, "{b}");
    let (s, b) = c.hand_back(&conv_id, "u-agent", "Over to you").await;
    assert_eq!(s, StatusCode::OK, "{b}");
    // the customer asks again: a newer item, queued
    let (s, r) = c.inbound("wc-1", "m2", "I still want a real person").await;
    assert_eq!(s, StatusCode::OK, "{r}");
    assert_eq!(r["item_id"], "HO-2", "{r}");
    wait_thread(&c, "HO-2").await;
    let before = owner_lines(&c, &conv_id).await;
    let (s, b) = c
        .internal(
            STAFF_DOOR,
            staff(&c, w, Some("agent@alpha.example"), "thread-HO-1", "s1"),
        )
        .await;
    assert_eq!((s, code(&b)), (StatusCode::CONFLICT, "closed"), "{b}");
    // HO-2 untouched: still queued, the queue owns the conversation, nothing sent or stored
    assert_eq!(c.item("HO-2").await["state"], "queued");
    assert_eq!(owner_of(&c, &conv_id).await.owner, Owner::Queue);
    assert_eq!(owner_lines(&c, &conv_id).await, before);
    assert!(c.edge.delivered().is_empty());
    // in HO-2's own thread the reply takes HO-2
    let (s, b) = c
        .internal(
            STAFF_DOOR,
            staff(&c, w, Some("agent@alpha.example"), "thread-HO-2", "s2"),
        )
        .await;
    assert_eq!(s, StatusCode::OK, "{b}");
    assert_eq!(b["item_id"], "HO-2", "{b}");
    assert_eq!(
        owner_of(&c, &conv_id).await.owner,
        Owner::User("u-agent".into())
    );
}

/// Issue #303: a Telegram `/close` command in the handover topic resolves the item through the worker-thread close
/// path and tells the customer; the command text is never a reply.
#[tokio::test]
async fn a_telegram_close_command_resolves_the_item_and_tells_the_customer() {
    let c = conv::setup().await;
    let w = telegram_worker_thread(&c).await;
    let conv_id = c.conversation_of("HO-1").await;
    // not a staff email: refused, nothing changes
    let (s, b) = c
        .internal(
            STAFF_DOOR,
            telegram_command(
                &c,
                w,
                Some("obs@alpha.example"),
                "thread-HO-1",
                "close",
                "s0",
            ),
        )
        .await;
    assert_eq!((s, code(&b)), (StatusCode::FORBIDDEN, "not_staff"));
    let before = c.edge.delivered().len();
    let (s, b) = c
        .internal(
            STAFF_DOOR,
            telegram_command(
                &c,
                w,
                Some("agent@alpha.example"),
                "thread-HO-1",
                "close",
                "s1",
            ),
        )
        .await;
    assert_eq!(s, StatusCode::OK, "{b}");
    assert_eq!(b, json!({"status": "closed", "item_id": "HO-1"}));
    assert_eq!(c.item("HO-1").await["state"], "resolved");
    assert_eq!(owner_of(&c, &conv_id).await.owner, Owner::Agent);
    let sent = c.edge.delivered();
    let texts: Vec<String> = sent[before..]
        .iter()
        .filter_map(|d| d["message"]["text"].as_str().map(str::to_string))
        .collect();
    assert!(
        texts
            .iter()
            .any(|t| t == agent_api::conversations::internal::RESOLVED_TEXT),
        "{texts:?}"
    );
    assert!(!texts.iter().any(|t| t.contains("/close")), "{texts:?}");
    // the command never became a staff reply row
    assert_eq!(
        c.texts(&format!(
            "SELECT count(*)::text FROM conversation_message WHERE conversation_id = '{conv_id}' AND role = 'staff'"
        ))
        .await,
        ["0"]
    );
}

/// @verify=CHAT-HIDE-1: what a customer wrote to a person stays with that person
/// CHAT-HIDE-1: what the customer wrote to staff reaches no later prompt: not after Resolve, not after `/close`, not
/// after "back to the assistant". Each message is marked as let through by a gate and the case as resolved, so that the
/// handover alone keeps them out.
#[tokio::test]
async fn a_handovers_messages_reach_no_later_prompt() {
    use agent_api::conversations::{recent, store};
    for end in ["resolve", "close", "auto"] {
        let c = conv::setup().await;
        let w = telegram_worker_thread(&c).await;
        let conv_id = c.conversation_of("HO-1").await;
        let (s, b) = c.inbound("wc-1", "m2", "it is about my mortgage").await;
        assert_eq!(s, StatusCode::OK, "{b}");
        let (s, b) = if end == "resolve" {
            let (s, b) = c.take(&conv_id, "u-agent", "queue").await;
            assert_eq!(s, StatusCode::OK, "{b}");
            c.resolve("HO-1", "u-agent", json!({"outcome": "resolved"}))
                .await
        } else {
            let command =
                telegram_command(&c, w, Some("agent@alpha.example"), "thread-HO-1", end, "s1");
            c.internal(STAFF_DOOR, command).await
        };
        assert_eq!(s, StatusCode::OK, "{end}: {b}");
        for sql in [
            "UPDATE conversation_message SET admitted = true WHERE role = 'customer'",
            "UPDATE agent_case SET status = 'resolved', escalation_reason = NULL",
        ] {
            sqlx::query(sql).execute(&c.e.owner).await.unwrap();
        }
        let linked = c
            .texts(
                "SELECT m.text FROM conversation_message m JOIN agent_handover_items h USING (job_id, case_id) \
                  WHERE m.role = 'customer' ORDER BY m.at_ms, m.message_id",
            )
            .await;
        assert_eq!(
            linked,
            ["I want a real person", "it is about my mortgage"],
            "{end}: both messages are of the handover's case"
        );
        // an exchange with the assistant since then is given; nothing of the handover is
        c.customer_case("wc-1", "m8", "What does it cost?").await;
        sqlx::query("UPDATE conversation_message SET admitted = true WHERE external_id = 'm8'")
            .execute(&c.e.owner)
            .await
            .unwrap();
        sqlx::query("UPDATE agent_case SET status = 'resolved'")
            .execute(&c.e.owner)
            .await
            .unwrap();
        let (_, case_id) = c.customer_case("wc-1", "m9", "And per year?").await;
        let id: Uuid = c
            .texts("SELECT message_id::text FROM conversation_message WHERE external_id = 'm9'")
            .await[0]
            .parse()
            .unwrap();
        let mut tx = store::begin_job(&c.e.state.db, c.t, c.job).await.unwrap();
        for case in [None, Some(case_id.as_str())] {
            let earlier = recent::before(&mut tx, &conv_id, id, case)
                .await
                .unwrap()
                .unwrap_or_else(|| panic!("{end}: no earlier lines"));
            assert_eq!(
                earlier["lines"],
                json!([{"from": "customer", "text": "What does it cost?"}]),
                "{end}"
            );
        }
        tx.commit().await.unwrap();
    }
}

/// Issue #303: a Telegram `/auto` command in the handover topic hands the conversation back to the agent.
#[tokio::test]
async fn a_telegram_auto_command_hands_the_conversation_back() {
    let c = conv::setup().await;
    let w = telegram_worker_thread(&c).await;
    let conv_id = c.conversation_of("HO-1").await;
    let (s, b) = c
        .internal(
            STAFF_DOOR,
            telegram_command(
                &c,
                w,
                Some("agent@alpha.example"),
                "thread-HO-1",
                "auto",
                "s1",
            ),
        )
        .await;
    assert_eq!(s, StatusCode::OK, "{b}");
    assert_eq!(b, json!({"status": "handed_back", "item_id": "HO-1"}));
    assert_eq!(c.item("HO-1").await["state"], "returned_to_agent");
    assert_eq!(owner_of(&c, &conv_id).await.owner, Owner::Agent);
    let line = c
        .texts(&format!(
            "SELECT text FROM conversation_message WHERE conversation_id = '{conv_id}' \
               AND role = 'system' AND author = 'hand_back'"
        ))
        .await;
    assert_eq!(line.len(), 1, "{line:?}");
    assert!(
        line[0].ends_with("handed back by staff command"),
        "{line:?}"
    );
    assert!(
        c.edge.delivered().is_empty(),
        "nothing sent to the customer"
    );
    // already agent-owned: a repeated /auto changes nothing and still answers handed_back
    let (s, b) = c
        .internal(
            STAFF_DOOR,
            telegram_command(
                &c,
                w,
                Some("agent@alpha.example"),
                "thread-HO-1",
                "auto",
                "s2",
            ),
        )
        .await;
    assert_eq!(
        (s, b["status"].as_str()),
        (StatusCode::OK, Some("handed_back")),
        "{b}"
    );
    assert_eq!(
        c.texts(&format!(
            "SELECT count(*)::text FROM conversation_message WHERE conversation_id = '{conv_id}' \
               AND role = 'system' AND author = 'hand_back'"
        ))
        .await,
        ["1"]
    );
}

/// Issue #303: `/block` has no backing ban mechanism and is refused; the item stays queued and nothing is sent.
#[tokio::test]
async fn a_telegram_block_command_is_refused_without_banning() {
    let c = conv::setup().await;
    let w = telegram_worker_thread(&c).await;
    let (s, b) = c
        .internal(
            STAFF_DOOR,
            telegram_command(
                &c,
                w,
                Some("agent@alpha.example"),
                "thread-HO-1",
                "block",
                "s1",
            ),
        )
        .await;
    assert_eq!(
        (s, code(&b)),
        (StatusCode::UNPROCESSABLE_ENTITY, "unsupported_command"),
        "{b}"
    );
    assert_eq!(c.item("HO-1").await["state"], "queued");
    assert!(c.edge.delivered().is_empty());
}

/// The T2 race: a customer's "talk to a person" and a Take of the agent-owned conversation at once. Both queue under
/// the conversation's control lock and owner row (ownership::guard): exactly one open item, and the owner matches
/// whichever came first.
#[tokio::test]
async fn an_inbound_handover_request_and_a_take_leave_one_open_item() {
    let c = conv::setup().await;
    // which side came first, per round (logged; the invariant holds either way)
    let (mut take_first, mut inbound_first) = (0, 0);
    for round in 0..5 {
        let wc = format!("wc-race{round}");
        let (conv_id, _) = c
            .customer_session_case(&wc, &format!("{wc}-1"), "Hello")
            .await;
        let msg = format!("{wc}-2");
        let (inbound, take) = tokio::join!(
            c.inbound(&wc, &msg, "I want a real person"),
            c.take(&conv_id, "u-agent", "agent")
        );
        assert_eq!(inbound.0, StatusCode::OK, "round {round}: {}", inbound.1);
        assert_eq!(
            inbound.1["status"], "queued",
            "round {round}: {}",
            inbound.1
        );
        let open = c
            .texts(&format!(
                "SELECT id || '|' || state FROM agent_handover_items \
                  WHERE conversation_id = '{conv_id}' AND state NOT IN ('resolved', 'returned_to_agent')"
            ))
            .await;
        assert_eq!(open.len(), 1, "round {round}: {open:?}");
        let item = inbound.1["item_id"].as_str().unwrap_or_default();
        assert!(
            open[0].starts_with(&format!("{item}|")),
            "round {round}: the inbound names the one open item: {open:?} {}",
            inbound.1
        );
        let owner = owner_of(&c, &conv_id).await.owner;
        match take.0 {
            // the Take first: its item absorbs the customer's message
            StatusCode::OK => {
                take_first += 1;
                assert_eq!(owner, Owner::User("u-agent".into()), "round {round}");
                assert_eq!(take.1["item_id"].as_str(), Some(item), "round {round}");
                assert!(open[0].ends_with("|assigned"), "round {round}: {open:?}");
            }
            // the customer first: the queue owns it, the Take sees a changed owner
            StatusCode::CONFLICT => {
                inbound_first += 1;
                assert_eq!(code(&take.1), "owner_changed", "round {round}: {}", take.1);
                assert_eq!(owner, Owner::Queue, "round {round}");
                assert!(open[0].ends_with("|queued"), "round {round}: {open:?}");
            }
            s => panic!("round {round}: take answered {s}: {}", take.1),
        }
    }
    eprintln!("inbound vs Take race: Take first {take_first}, inbound first {inbound_first}");
    assert_eq!(take_first + inbound_first, 5, "every round checked");
}

#[tokio::test]
async fn a_worker_retry_redelivers_what_failed() {
    use std::sync::atomic::Ordering;
    let c = conv::setup().await;
    let w = worker_thread(&c).await;
    let door = "/api/internal/channel/staff";
    c.edge.fail.store(true, Ordering::SeqCst);
    let (s, b) = c
        .internal(
            door,
            staff(&c, w, Some("agent@alpha.example"), "thread-HO-1", "s1"),
        )
        .await;
    assert_eq!((s, code(&b)), (StatusCode::BAD_GATEWAY, "delivery_failed"));
    c.edge.fail.store(false, Ordering::SeqCst);
    let (s, b) = c
        .internal(
            door,
            staff(&c, w, Some("agent@alpha.example"), "thread-HO-1", "s1"),
        )
        .await;
    assert_eq!(
        (s, b["status"].as_str()),
        (StatusCode::OK, Some("delivered")),
        "{b}"
    );
    let (_, b) = c
        .internal(
            door,
            staff(&c, w, Some("agent@alpha.example"), "thread-HO-1", "s1"),
        )
        .await;
    assert_eq!(
        b["status"], "stored",
        "delivered once: the next retry stores nothing new"
    );
    assert_eq!(
        c.edge.delivered().len(),
        2,
        "one failed attempt, one delivery"
    );
    assert_eq!(
        c.texts("SELECT count(*)::text FROM conversation_message WHERE role = 'staff' AND delivered_at IS NOT NULL")
            .await,
        ["1"]
    );
}

fn history_url(c: &Ctx, id: &str, binding: Uuid, after: i64) -> String {
    format!(
        "/api/internal/channel/conversations/{id}/messages?tenant={}&job_id={}&binding_id={binding}&after_ms={after}",
        c.t, c.job
    )
}

#[tokio::test]
async fn web_chat_reconnect_reads_customer_facing_lines_only() {
    let c = conv::setup().await;
    let (id, _) = c.customer_case("wc-1", "m1", "Hello").await;
    // a Take and a Hand back each write a system line (staff names, the note to the agent): never shown to the
    // visitor
    let (s, r) = c.take(&id, "u-agent", "agent").await;
    assert_eq!(s, StatusCode::OK, "{r}");
    let (s, r) = c.hand_back(&id, "u-agent", "Over to you").await;
    assert_eq!(s, StatusCode::OK, "{r}");
    assert_eq!(
        c.texts("SELECT count(*)::text FROM conversation_message WHERE role = 'system'")
            .await,
        ["2"]
    );
    let (s, b) = c.internal_get(&history_url(&c, &id, c.wc, 0)).await;
    assert_eq!(s, StatusCode::OK, "{b}");
    let roles: Vec<&str> = b["messages"]
        .as_array()
        .unwrap()
        .iter()
        .map(|m| m["role"].as_str().unwrap())
        .collect();
    assert_eq!(roles, ["customer"]);
    let last = b["messages"][0]["at_ms"].as_i64().unwrap();
    let (_, b) = c.internal_get(&history_url(&c, &id, c.wc, last)).await;
    assert_eq!(b["messages"], json!([]));
    let (s, b) = c.internal_get(&history_url(&c, "conv-nope", c.wc, 0)).await;
    assert_eq!(
        (s, code(&b)),
        (StatusCode::NOT_FOUND, "conversation_not_found")
    );
    // the conversation is read only through the binding it arrived on
    let other: Uuid = sqlx::query_scalar(
        "INSERT INTO connector_bindings (tenant_id, job_id, kind, side, external_id, created_by, verified_at) \
         VALUES ($1, $2, 'web_chat', 'customer', 'wk_second', 'test', now()) RETURNING id",
    )
    .bind(c.t)
    .bind(c.job)
    .fetch_one(&c.e.owner)
    .await
    .unwrap();
    let (s, b) = c.internal_get(&history_url(&c, &id, other, 0)).await;
    assert_eq!(
        (s, code(&b)),
        (StatusCode::NOT_FOUND, "conversation_not_found")
    );
    let (s, b) = c
        .internal_get(&format!(
            "/api/internal/channel/conversations/{id}/messages"
        ))
        .await;
    assert_eq!((s, code(&b)), (StatusCode::BAD_REQUEST, "invalid_query"));
}

#[tokio::test]
async fn inbound_refuses_unknown_scopes() {
    let c = conv::setup().await;
    let mut body = json!({
        "kind": "web_chat", "tenant": Uuid::new_v4(), "job_id": c.job, "binding_id": c.wc,
        "conversation": {"channel": "web_chat", "id": "wc-1", "route": {}},
        "message_id": "m1", "party": {"id": "cust", "verified": false}, "text": "hi",
        "external_id": "wk_test", "job_key": "j1",
    });
    let (s, b) = c
        .internal("/api/internal/channel/inbound", body.clone())
        .await;
    assert_eq!((s, code(&b)), (StatusCode::NOT_FOUND, "tenant_not_found"));
    body["tenant"] = json!(c.t);
    body["job_id"] = json!(Uuid::new_v4());
    let (s, b) = c
        .internal("/api/internal/channel/inbound", body.clone())
        .await;
    assert_eq!((s, code(&b)), (StatusCode::NOT_FOUND, "binding_not_found"));
    body["job_id"] = json!(c.job);
    body["kind"] = json!("staff");
    let (s, b) = c.internal("/api/internal/channel/inbound", body).await;
    assert_eq!(
        (s, code(&b)),
        (StatusCode::UNPROCESSABLE_ENTITY, "invalid_channel")
    );
    let (s, b) = c.internal("/api/internal/channel/inbound", json!({})).await;
    assert_eq!((s, code(&b)), (StatusCode::BAD_REQUEST, "invalid_body"));
}

/// Customer rows stored for Telegram update 9001.
async fn stored(c: &Ctx) -> i64 {
    sqlx::query_scalar(
        "SELECT count(*) FROM conversation_message WHERE external_id = '9001' AND role = 'customer'",
    )
    .fetch_one(&c.e.owner)
    .await
    .unwrap()
}

/// B7 R6 persist-before-200 as amended by D109: a message the agent would answer is a runtime turn, so even its
/// `accept_only` call is refused 409 `job_not_live` (nothing stored, the provider resends) while the job has no live
/// release. The runtime's accept-then-answer is tests/kh `t6_answer_path`.
#[tokio::test]
async fn accept_only_of_a_job_without_a_live_release_is_409_and_stores_nothing() {
    let c = conv::setup().await;
    let tg = create(
        &c,
        "j1",
        "u-int",
        json!({"kind": "telegram", "side": "customer", "label": "Test bot",
               "settings": {"allowed_user_ids": [42]},
               "credential": {"bot_token": "123456789:test-not-a-real-bot-token-000000",
                              "webhook_secret": "test-webhook-secret-0001"}}),
    )
    .await;
    for accept in [true, false] {
        let mut b = json!({
            "kind": "telegram", "external_id": "123456789", "binding_id": tg["id"],
            "tenant": c.t, "job_id": c.job, "job_key": "j1",
            "conversation": {"channel": "telegram", "id": "42", "route": {}},
            "message_id": "9001", "party": {"id": "42", "name": "Ada", "verified": true},
            "text": "Where is my order?",
        });
        if accept {
            b["accept_only"] = json!(true);
        }
        let (s, r) = c.internal("/api/internal/channel/inbound", b).await;
        assert_eq!(
            (s, code(&r)),
            (StatusCode::CONFLICT, "job_not_live"),
            "accept_only={accept}: {r}"
        );
    }
    assert_eq!(stored(&c).await, 0);
    assert_eq!(c.backend.calls(), 0);
}

// ---- R6 follow-ups: a resent handover accept, the stuck-accept sweeper -------------------------------------------

const INBOUND: &str = "/api/internal/channel/inbound";

/// A Telegram customer binding (as `accept_only_stores_first_and_the_answer_comes_from_the_second_call`).
async fn telegram(c: &Ctx) -> Value {
    create(
        c,
        "j1",
        "u-int",
        json!({"kind": "telegram", "side": "customer", "label": "Test bot",
               "settings": {"allowed_user_ids": [42]},
               "credential": {"bot_token": "123456789:test-not-a-real-bot-token-000000",
                              "webhook_secret": "test-webhook-secret-0001"}}),
    )
    .await
}

/// Telegram update `msg` from Ada (chat 42) on `tg`.
fn tg_body(c: &Ctx, tg: &Value, msg: &str, text: &str, accept: bool) -> Value {
    let mut b = json!({
        "kind": "telegram", "external_id": "123456789", "binding_id": tg["id"],
        "tenant": c.t, "job_id": c.job, "job_key": "j1",
        "conversation": {"channel": "telegram", "id": "42", "route": {}},
        "message_id": msg, "party": {"id": "42", "name": "Ada", "verified": true},
        "text": text,
    });
    if accept {
        b["accept_only"] = json!(true);
    }
    b
}

/// One text count through the owner pool.
async fn count(c: &Ctx, sql: &str) -> String {
    c.texts(sql).await.into_iter().next().unwrap_or_default()
}

/// R6 + handover: the first accept of "a person, please" queued the item, but the edge's accept budget ran out
/// (it delivered nothing). The provider's resend of the SAME message gets the same `queued` with the notice (not
/// `duplicate`), so the customer is told once; the item and the stored notice exist once. Once a later message
/// arrived, a resend of either is a duplicate (no second notice).
#[tokio::test]
async fn a_resent_handover_accept_gets_its_notice() {
    let c = conv::setup().await;
    let tg = telegram(&c).await;
    let (s, a) = c
        .internal(
            INBOUND,
            tg_body(&c, &tg, "9001", "I want to talk to a human", true),
        )
        .await;
    assert_eq!(s, StatusCode::OK, "{a}");
    assert_eq!(
        (
            a["status"].as_str(),
            a["notice"].as_bool(),
            a["item_id"].as_str()
        ),
        (Some("queued"), Some(true), Some("HO-1")),
        "{a}"
    );
    // the edge timed out and forgot the update: Telegram resends it
    let (s, r) = c
        .internal(
            INBOUND,
            tg_body(&c, &tg, "9001", "I want to talk to a human", true),
        )
        .await;
    assert_eq!(s, StatusCode::OK, "{r}");
    assert_eq!(
        (
            r["status"].as_str(),
            r["notice"].as_bool(),
            r["item_id"].as_str()
        ),
        (Some("queued"), Some(true), Some("HO-1")),
        "the resend carries the notice: {r}"
    );
    assert_eq!(r["case_id"], a["case_id"]);
    assert_eq!(
        count(&c, "SELECT count(*)::text FROM agent_handover_items").await,
        "1"
    );
    assert_eq!(
        count(
            &c,
            "SELECT count(*)::text FROM conversation_message WHERE author = 'handover_notice'"
        )
        .await,
        "1",
        "the notice is stored once"
    );
    assert_eq!(stored(&c).await, 1);
    // a later message while the item is open: queued, no notice
    let (_, m2) = c
        .internal(INBOUND, tg_body(&c, &tg, "9002", "hello?", true))
        .await;
    assert_eq!(
        (m2["status"].as_str(), m2["notice"].as_bool()),
        (Some("queued"), Some(false)),
        "{m2}"
    );
    for msg in ["9001", "9002"] {
        let (_, d) = c
            .internal(INBOUND, tg_body(&c, &tg, msg, "again", true))
            .await;
        assert_eq!(d["status"], "duplicate", "{msg}: {d}");
    }
    assert_eq!(
        c.backend.calls(),
        0,
        "a queued conversation is not answered"
    );
    assert_eq!(
        count(&c, "SELECT count(*)::text FROM agent_handover_items").await,
        "1"
    );
}

/// R6 across edge pods: once an edge reported the notice delivered (`handover/notice-delivered`), a resent accept of
/// the queuing message is `duplicate` (the edge's dedupe is per process, so another pod would send it again). The ack
/// is idempotent, 204 also for an unknown item, and key-gated like every internal route.
#[tokio::test]
async fn a_delivered_notice_is_not_sent_again() {
    let c = conv::setup().await;
    let tg = telegram(&c).await;
    let (_, a) = c
        .internal(
            INBOUND,
            tg_body(&c, &tg, "9101", "I want to talk to a human", true),
        )
        .await;
    assert_eq!(
        (a["status"].as_str(), a["notice"].as_bool()),
        (Some("queued"), Some(true)),
        "{a}"
    );
    let conv_id = a["conversation_id"].as_str().unwrap().to_string();
    let ack_in = |conv: &str, item: &str| json!({"binding_id": tg["id"], "kind": "telegram", "tenant": c.t, "job_id": c.job, "conversation_id": conv, "item_id": item});
    let ack = |item: &str| ack_in(&conv_id, item);
    // no edge key: refused
    let (s, _) = send(
        &c.e.app,
        common::json("POST", NOTICE_DELIVERED, None, ack("HO-1")),
    )
    .await;
    assert_eq!(s, StatusCode::UNAUTHORIZED);
    // before the ack a resend still carries the notice (the first accept may have timed out at the edge)
    let (_, r) = c
        .internal(
            INBOUND,
            tg_body(&c, &tg, "9101", "I want to talk to a human", true),
        )
        .await;
    assert_eq!(
        (r["status"].as_str(), r["notice"].as_bool()),
        (Some("queued"), Some(true)),
        "{r}"
    );
    // another conversation's ack does not stamp this item
    let (s, b) = c
        .internal(NOTICE_DELIVERED, ack_in("CONV-OTHER", "HO-1"))
        .await;
    assert_eq!(s, StatusCode::NO_CONTENT, "{b}");
    assert_eq!(
        count(
            &c,
            "SELECT count(*)::text FROM agent_handover_items WHERE notice_delivered_at IS NOT NULL"
        )
        .await,
        "0"
    );
    for item in ["HO-1", "HO-1", "HO-999"] {
        let (s, b) = c.internal(NOTICE_DELIVERED, ack(item)).await;
        assert_eq!(s, StatusCode::NO_CONTENT, "{item}: {b}");
    }
    assert_eq!(
        count(
            &c,
            "SELECT count(*)::text FROM agent_handover_items WHERE notice_delivered_at IS NOT NULL"
        )
        .await,
        "1"
    );
    let (s, d) = c
        .internal(
            INBOUND,
            tg_body(&c, &tg, "9101", "I want to talk to a human", true),
        )
        .await;
    assert_eq!(s, StatusCode::OK, "{d}");
    assert_eq!(
        d["status"], "duplicate",
        "no second notice once delivered: {d}"
    );
    // the item is still queued; the stored notice exists once
    assert_eq!(
        count(&c, "SELECT state FROM agent_handover_items").await,
        "queued"
    );
    assert_eq!(
        count(
            &c,
            "SELECT count(*)::text FROM conversation_message WHERE author = 'handover_notice'"
        )
        .await,
        "1"
    );
}

/// R6 "once" on the sweeper's path: when the stuck-accept sweeper's answer is a newly queued handover, it delivers
/// the handover notice itself (`answer_sweeper::deliver_answer`, the edge's `/internal/deliver`) and, once the edge
/// took it, stamps the item `notice_delivered_at` as the edge's `handover/notice-delivered` ack would. Without the
/// stamp the provider's resend of the queuing accept would get `queued` with the notice again (a second notice). A
/// delivery the edge refused leaves the item unstamped, so the resend still carries the notice.
#[tokio::test]
async fn a_handover_notice_the_sweeper_delivered_is_not_sent_again() {
    use agent_api::channels::core::InboundResp;
    use agent_api::conversations::answer_sweeper::deliver_answer;
    use std::sync::atomic::Ordering;
    let c = conv::setup().await;
    let tg = telegram(&c).await;
    let (_, a) = c
        .internal(
            INBOUND,
            tg_body(&c, &tg, "9201", "I want to talk to a human", true),
        )
        .await;
    assert_eq!(
        (a["status"].as_str(), a["notice"].as_bool()),
        (Some("queued"), Some(true)),
        "{a}"
    );
    let conv_id = a["conversation_id"].as_str().unwrap().to_string();
    let item_id = a["item_id"].as_str().unwrap().to_string();
    let resp = InboundResp::Queued {
        text: "A colleague will reply here.".into(),
        conversation_id: conv_id.clone(),
        case_id: a["case_id"].as_str().unwrap().to_string(),
        item_id: item_id.clone(),
        notice: true,
        eta_minutes: None,
    };
    let scope = Scope {
        tenant: c.t,
        job_id: c.job,
        job_key: "j1".to_string(),
    };
    const STAMPED: &str =
        "SELECT count(*)::text FROM agent_handover_items WHERE notice_delivered_at IS NOT NULL";
    // the edge refuses every attempt: nothing is stamped, the resend still carries the notice
    c.edge.fail.store(true, Ordering::SeqCst);
    deliver_answer(&c.e.state, &scope, &conv_id, &resp)
        .await
        .unwrap();
    c.edge.fail.store(false, Ordering::SeqCst);
    assert!(!c.edge.delivered().is_empty(), "the notice was attempted");
    assert_eq!(count(&c, STAMPED).await, "0");
    let (_, r) = c
        .internal(
            INBOUND,
            tg_body(&c, &tg, "9201", "I want to talk to a human", true),
        )
        .await;
    assert_eq!(
        (r["status"].as_str(), r["notice"].as_bool()),
        (Some("queued"), Some(true)),
        "an undelivered notice is offered again: {r}"
    );
    // the sweeper delivers it: the item is stamped
    let before = c.edge.delivered().len();
    deliver_answer(&c.e.state, &scope, &conv_id, &resp)
        .await
        .unwrap();
    let d = c.edge.delivered();
    assert_eq!(d.len(), before + 1, "delivered once: {d:?}");
    assert_eq!(d[before]["message"]["kind"], "handover_notice", "{d:?}");
    assert_eq!(d[before]["binding_id"], tg["id"]);
    assert_eq!(count(&c, STAMPED).await, "1");
    // the provider resends the queuing accept: no second notice
    let (s, r) = c
        .internal(
            INBOUND,
            tg_body(&c, &tg, "9201", "I want to talk to a human", true),
        )
        .await;
    assert_eq!(s, StatusCode::OK, "{r}");
    assert_eq!(
        r["status"], "duplicate",
        "no second notice once delivered: {r}"
    );
    assert_eq!(
        count(&c, "SELECT state FROM agent_handover_items").await,
        "queued"
    );
    assert_eq!(c.backend.calls(), 0);
}

const NOTICE_DELIVERED: &str = "/api/internal/channel/handover/notice-delivered";

/// Make every armed message due now (as if `answer_sweeper::STUCK_AFTER` had passed).
async fn age(c: &Ctx) {
    sqlx::query(
        "UPDATE conversation_message SET answer_due_at = now() - interval '1 second' \
          WHERE answer_due_at IS NOT NULL",
    )
    .execute(&c.e.owner)
    .await
    .unwrap();
}

/// R6: a message stored by `accept_only` whose edge never asked for the answer (every provider retry timed out) is
/// answered by the sweeper once it is due — on the runtime (D109: job `j1` is live and served, binds no qualifier, so
/// the turn answers `TURN_FAILED`; the model backend is never called) — and delivered through the edge's
/// `/internal/deliver`; a second sweep does nothing, and the edge's late answer call is a duplicate.
#[tokio::test]
async fn a_stuck_accept_is_answered_and_delivered_once_by_the_sweeper() {
    use agent_api::conversations::answer_sweeper::sweep_once;
    use agent_api::turn::TURN_FAILED;
    let c = conv::setup_runtime(redis_env::api_vars("ci-stuck-accept").await).await;
    let tg = telegram(&c).await;
    let (_, a) = c
        .internal(
            INBOUND,
            tg_body(&c, &tg, "9001", "Where is my order?", true),
        )
        .await;
    assert_eq!(a["status"], "accepted", "{a}");
    // not due yet: the edge's own answer call has its minute
    assert_eq!(sweep_once(&c.e.state).await.unwrap(), 0);
    assert_eq!(c.backend.calls(), 0);
    age(&c).await;
    assert_eq!(sweep_once(&c.e.state).await.unwrap(), 1);
    assert_eq!(c.backend.calls(), 0, "never the model: the runtime answers");
    assert_eq!(
        c.texts("SELECT role || ':' || text FROM conversation_message ORDER BY at_ms, message_id")
            .await,
        [
            "customer:Where is my order?".to_string(),
            format!("agent:{TURN_FAILED}")
        ],
        "answered once"
    );
    let d = c.edge.delivered();
    assert_eq!(d.len(), 1, "delivered once: {d:?}");
    assert_eq!(d[0]["message"]["text"], TURN_FAILED);
    assert_eq!(d[0]["conversation"]["id"], "42");
    assert_eq!(d[0]["binding_id"], tg["id"]);
    // the second tick finds nothing
    age(&c).await;
    assert_eq!(sweep_once(&c.e.state).await.unwrap(), 0);
    assert_eq!(c.edge.delivered().len(), 1);
    // the edge's late answer call: already answered
    let (_, r) = c
        .internal(
            INBOUND,
            tg_body(&c, &tg, "9001", "Where is my order?", false),
        )
        .await;
    assert_eq!(r["status"], "duplicate", "{r}");
    assert_eq!(
        c.texts("SELECT role FROM conversation_message WHERE role = 'agent'")
            .await
            .len(),
        1,
        "one turn"
    );
    assert_eq!(c.backend.calls(), 0);
}

/// R6: the sweeper and the edge never both answer. While a sweeper holds a live claim the edge's answer call is a
/// duplicate (the sweeper delivers); once the edge's answer call answered (a runtime turn, D109), the sweeper finds
/// nothing to do.
#[tokio::test]
async fn the_sweeper_and_the_edge_answer_call_exclude_each_other() {
    use agent_api::conversations::answer_sweeper::sweep_once;
    use agent_api::turn::TURN_FAILED;
    let c = conv::setup_runtime(redis_env::api_vars("ci-sweep-exclusive").await).await;
    let tg = telegram(&c).await;
    for msg in ["9001", "9002"] {
        let (_, a) = c
            .internal(INBOUND, tg_body(&c, &tg, msg, "Where is my order?", true))
            .await;
        assert_eq!(a["status"], "accepted", "{a}");
    }
    // 9001: a sweeper (another replica) holds a live claim on it
    sqlx::query(
        "UPDATE conversation_message \
            SET answer_claim = gen_random_uuid(), answer_due_at = now() + interval '5 minutes' \
          WHERE external_id = '9001'",
    )
    .execute(&c.e.owner)
    .await
    .unwrap();
    let (_, r) = c
        .internal(
            INBOUND,
            tg_body(&c, &tg, "9001", "Where is my order?", false),
        )
        .await;
    assert_eq!(r["status"], "duplicate", "the sweeper answers it: {r}");
    assert_eq!(c.backend.calls(), 0);
    // 9002: the edge's answer call answers it and clears the mark; the sweeper then has nothing of it
    let (_, r) = c
        .internal(
            INBOUND,
            tg_body(&c, &tg, "9002", "Where is my order?", false),
        )
        .await;
    assert_eq!(r["status"], "answered", "{r}");
    assert_eq!(r["text"], TURN_FAILED, "{r}");
    assert_eq!(c.backend.calls(), 0, "never the model");
    assert_eq!(
        count(
            &c,
            "SELECT count(*)::text FROM conversation_message \
              WHERE external_id = '9002' AND answer_due_at IS NOT NULL"
        )
        .await,
        "0"
    );
    sqlx::query(
        "UPDATE conversation_message SET answer_due_at = now() - interval '1 second' \
          WHERE answer_due_at IS NOT NULL AND external_id <> '9001'",
    )
    .execute(&c.e.owner)
    .await
    .unwrap();
    assert_eq!(sweep_once(&c.e.state).await.unwrap(), 0);
    assert_eq!(c.backend.calls(), 0);
    assert!(
        c.edge.delivered().is_empty(),
        "the edge delivered 9002 itself"
    );
}

// ---- the web chat customer stream (crate::conversations::webchat_stream) -----------------------------------------

fn stream_url(c: &Ctx, conv: &str, binding: Uuid) -> String {
    format!(
        "/api/internal/channel/webchat/conversations/{conv}/events?tenant={}&job_id={}&binding_id={binding}",
        c.t, c.job
    )
}

#[tokio::test]
async fn the_web_chat_stream_is_key_gated_and_read_through_its_binding() {
    let c = conv::setup().await;
    let (id, _) = c.customer_case("wc-1", "m1", "Hello").await;
    for auth in [None, Some("Bearer nope")] {
        let (s, _) = send(&c.e.app, get_with(&stream_url(&c, &id, c.wc), auth)).await;
        assert_eq!(s, StatusCode::UNAUTHORIZED, "{auth:?}");
    }
    let (s, b) = c.internal_get(&stream_url(&c, "conv-nope", c.wc)).await;
    assert_eq!(
        (s, code(&b)),
        (StatusCode::NOT_FOUND, "conversation_not_found")
    );
    let (s, b) = c.internal_get(&stream_url(&c, &id, Uuid::new_v4())).await;
    assert_eq!((s, code(&b)), (StatusCode::NOT_FOUND, "binding_not_found"));
}

/// One agent-edge replica in front of the agent-api at `core`, serving the job's web chat binding (`wk_test`).
fn edge_replica(c: &Ctx, core: &Arc<CoreLink>) -> EdgeState {
    let mut st = EdgeState::new(Registry::default(), Arc::new(Unconfigured));
    st.core = Some(core.clone());
    st.bindings.replace_core(vec![Binding {
        id: Some(c.wc),
        kind: ChannelKind::WebChat,
        side: Side::Customer,
        external_id: "wk_test".into(),
        scope: Scope {
            tenant: c.t,
            job_id: c.job,
            job_key: "j1".into(),
        },
        env: "prod".into(),
        settings: json!({}),
        credential: None,
    }]);
    st.webchat = Some(Arc::new(WebChat::new(WebChatConfig {
        bindings: BTreeMap::new(),
        allowed_origins: BTreeSet::new(),
        public_url: "https://chat.nonagentic.ai".into(),
    })));
    st
}

/// Read `body` until `want` arrived (or the stream ended / 5 s passed); everything read.
async fn read_until(body: &mut Body, want: &str) -> String {
    read_until_matching(body, |seen| seen.contains(want)).await
}

async fn read_until_matching(body: &mut Body, arrived: impl Fn(&str) -> bool) -> String {
    let mut seen = String::new();
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(5);
    while !arrived(&seen) {
        let Ok(Some(frame)) = tokio::time::timeout_at(deadline, body.frame()).await else {
            break;
        };
        if let Ok(d) = frame.unwrap().into_data() {
            seen.push_str(&String::from_utf8_lossy(&d));
        }
    }
    seen
}

fn owner_events(seen: &str) -> Vec<Value> {
    seen.split("\n\n")
        .filter(|frame| frame.lines().any(|line| line == "event: owner"))
        .filter_map(|frame| {
            let data = frame.lines().find_map(|line| line.strip_prefix("data: "))?;
            serde_json::from_str(data).ok()
        })
        .collect()
}

#[tokio::test]
async fn a_web_chat_delivery_reaches_the_customer_through_every_edge_replica() {
    // agent-api on Redis (the fan-out every replica shares), served on a port the edge replicas call
    let vars = redis_env::api_vars("ci-wc-stream").await;
    let c = conv::setup_with(|v| v.extend(vars)).await;
    let (id, _) = c.customer_case("wc-1", "m1", "Hello").await;
    let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = l.local_addr().unwrap();
    let app = c.e.app.clone();
    tokio::spawn(async move { axum::serve(l, app).await.unwrap() });
    let key = InternalKey::new(EDGE_KEY).unwrap();
    let core = Arc::new(CoreLink::new(format!("http://{addr}"), key.clone()).unwrap());
    // the widget's conversation token, as the edge issued it on the first answer
    let conv_id = webchat::new_conversation_id();
    let token = webchat::issue_token(&key, &conv_id, &format!("{id}~{}", c.wc));

    // the customer token is still the edge's check, before core is asked
    for bad in ["x", "0199aaaa-0000-7000-8000-000000000009.AAAA"] {
        let (s, b) = send(
            &router(edge_replica(&c, &core)),
            get_with(
                &format!("/api/webchat/conversations/{conv_id}/events?token={bad}"),
                None,
            ),
        )
        .await;
        assert_eq!(
            (s, code(&b)),
            (StatusCode::FORBIDDEN, "invalid_token"),
            "{bad}"
        );
    }

    // the stream also proves the SESSION: no session token, or one core does not know, opens nothing
    let session = format!("{}.c2Vzc2lvbi1zZWNyZXQ", Uuid::new_v4());
    for q in [String::new(), format!("&session={session}")] {
        let (s, b) = send(
            &router(edge_replica(&c, &core)),
            get_with(
                &format!("/api/webchat/conversations/{conv_id}/events?token={token}{q}"),
                None,
            ),
        )
        .await;
        assert_eq!(
            (s, code(&b)),
            (StatusCode::UNAUTHORIZED, "session_invalid"),
            "{q}"
        );
    }
    sqlx::query(
        "INSERT INTO web_chat_session (tenant_id, job_id, binding_id, token_hash, origin, ip_hash, expires_at, \
                                       conversation_id) \
         VALUES ($1, $2, $3, sha256($4::bytea), 'https://shop.example', sha256($4::bytea), now() + interval '1 hour', $5)",
    )
    .bind(c.t)
    .bind(c.job)
    .bind(c.wc)
    .bind(session.clone().into_bytes())
    .bind(&id)
    .execute(&c.e.owner)
    .await
    .unwrap();

    // a live session of the same binding that is not THIS conversation's own does not open its stream
    let other = format!("{}.b3RoZXItc2Vzc2lvbg", Uuid::new_v4());
    sqlx::query(
        "INSERT INTO web_chat_session (tenant_id, job_id, binding_id, token_hash, origin, ip_hash, expires_at) \
         VALUES ($1, $2, $3, sha256($4::bytea), 'https://shop.example', sha256($4::bytea), now() + interval '1 hour')",
    )
    .bind(c.t)
    .bind(c.job)
    .bind(c.wc)
    .bind(other.clone().into_bytes())
    .execute(&c.e.owner)
    .await
    .unwrap();
    let (s, b) = send(
        &router(edge_replica(&c, &core)),
        get_with(
            &format!("/api/webchat/conversations/{conv_id}/events?token={token}&session={other}"),
            None,
        ),
    )
    .await;
    assert_eq!((s, code(&b)), (StatusCode::UNAUTHORIZED, "session_invalid"));

    // a reload, a second tab and the short overlap while a closed stream is released all fit; only past the cap is
    // a stream refused with 429 + Retry-After, and dropping one frees the slot again
    let url =
        format!("/api/webchat/conversations/{conv_id}/events?token={token}&session={session}");
    let edge = router(edge_replica(&c, &core));
    let mut held = Vec::new();
    for n in 0..webchat::MAX_STREAMS_PER_CONVERSATION {
        let r = edge.clone().oneshot(get_with(&url, None)).await.unwrap();
        assert_eq!(r.status(), StatusCode::OK, "stream {n}");
        held.push(r.into_body());
    }
    let r = edge.clone().oneshot(get_with(&url, None)).await.unwrap();
    assert_eq!(r.status(), StatusCode::TOO_MANY_REQUESTS);
    assert_eq!(
        r.headers().get("retry-after").and_then(|v| v.to_str().ok()),
        Some("5")
    );
    let body = r.into_body().collect().await.unwrap().to_bytes();
    let v: Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(code(&v), "rate_limited", "{v}");
    drop(held.pop());
    let r = edge.clone().oneshot(get_with(&url, None)).await.unwrap();
    assert_eq!(r.status(), StatusCode::OK, "a freed slot is usable again");
    drop(held);
    drop(r);

    // two edge replicas, each holding a stream of the same conversation
    let mut bodies = Vec::new();
    for _ in 0..2 {
        let r = router(edge_replica(&c, &core))
            .oneshot(get_with(&url, None))
            .await
            .unwrap();
        assert_eq!(r.status(), StatusCode::OK);
        bodies.push(r.into_body());
    }
    // a delivery through core (the CSAT ask after a resolve): one edge accepts it, core publishes it
    let scope = Scope {
        tenant: c.t,
        job_id: c.job,
        job_key: "j1".into(),
    };
    assert!(
        staff::notify_customer(
            &c.e.state,
            &scope,
            &id,
            DeliverKind::CsatRequest,
            "How did we do? Reply 1-5",
            None,
            None,
        )
        .await
    );
    assert_eq!(c.edge.delivered().len(), 1, "accepted once");
    for body in &mut bodies {
        let seen = read_until(body, "How did we do? Reply 1-5").await;
        assert!(seen.contains("event: message"), "{seen}");
        assert!(seen.contains(r#""kind":"csat_request""#), "{seen}");
        // the id the accepting edge named
        assert!(seen.contains("id: out-"), "{seen}");
    }
    // a directly delivered answer (notify_customer/direct-delivery carrier, not the synchronous webchat turn)
    // carrying retry_after_s keeps the hint through the edge's customer SSE proxy
    assert!(
        staff::notify_customer(
            &c.e.state,
            &scope,
            &id,
            DeliverKind::Text,
            "The image service is busy; try again shortly.",
            None,
            Some(5),
        )
        .await
    );
    for body in &mut bodies {
        let seen = read_until(body, "retry_after_s").await;
        assert!(seen.contains(r#""retry_after_s":5"#), "{seen}");
        assert!(
            seen.contains("The image service is busy; try again shortly."),
            "{seen}"
        );
    }
}

#[tokio::test]
async fn a_console_frame_reaches_a_feed_on_another_replica_once() {
    use agent_api::conversations::hub::{EventHub, LocalHub};
    use agent_api::sse_hub::Bridge;
    let vars = redis_env::api_vars("ci-staff-frames").await;
    let c = conv::setup_with(|v| v.extend(vars)).await;
    let (id, _) = c.customer_case("wc-1", "m1", "Hello").await;
    // replica B: the same database and Redis, its own hub and bridge (what each agent-api process holds)
    let mut b = c.e.state.clone();
    let hub: Arc<dyn EventHub> = Arc::new(LocalHub::default());
    b.sse = b.redis.as_ref().map(|r| Bridge::new(r, hub.clone()));
    b.events = hub;
    let app_b = agent_api::router(b);
    let feed = format!("/api/jobs/j1/conversations/{id}/events");
    let token = common::person("u-admin", &[]);
    let mut bodies = Vec::new();
    for app in [&app_b, &c.e.app] {
        let r = app
            .clone()
            .oneshot(common::get(&feed, Some(&token)))
            .await
            .unwrap();
        assert_eq!(r.status(), StatusCode::OK);
        bodies.push(r.into_body());
    }
    // staff actions on replica A: Take, then Hand back (each publishes an `owner` frame)
    let (s, r) = c.take(&id, "u-agent", "agent").await;
    assert_eq!(s, StatusCode::OK, "take: {r}");
    let (s, r) = c.hand_back(&id, "u-agent", "Over to you").await;
    assert_eq!(s, StatusCode::OK, "hand back: {r}");
    // B (another process) gets both frames; A (the publisher) gets them back through the bridge, once
    for (replica, body) in ["B", "A"].into_iter().zip(&mut bodies) {
        let seen = read_until_matching(body, |seen| {
            owner_events(seen)
                .iter()
                .any(|event| event["owner"] == "agent")
        })
        .await;
        // Handover snapshots also embed an owner. Count only owner events, once for Take and once for Hand back.
        let owners = owner_events(&seen);
        for owner in ["user:u-agent", "agent"] {
            assert_eq!(
                owners
                    .iter()
                    .filter(|event| event["owner"] == owner)
                    .count(),
                1,
                "{replica}, {owner}: {seen}"
            );
        }
    }
}

// ---- web presence: the stream cursor and a card action ---------------------------------------------------------

/// A request to the edge with the widget's Origin, the session as Bearer and a JSON body.
fn edge_post(path: &str, body: Value, bearer: Option<&str>) -> Request<Body> {
    let mut b = Request::post(path)
        .header("content-type", "application/json")
        .header("origin", "https://chat.nonagentic.ai");
    if let Some(t) = bearer {
        b = b.header("authorization", format!("Bearer {t}"));
    }
    b.body(Body::from(body.to_string())).unwrap()
}

/// A real core on a port and one agent-edge replica in front of it.
async fn edge_and_core(c: &Ctx) -> axum::Router {
    let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = l.local_addr().unwrap();
    let app = c.e.app.clone();
    tokio::spawn(async move { axum::serve(l, app).await.unwrap() });
    let key = InternalKey::new(EDGE_KEY).unwrap();
    let core = Arc::new(CoreLink::new(format!("http://{addr}"), key).unwrap());
    router(edge_replica(c, &core))
}

/// A session and its first answered message: `(session token, widget conversation id, conversation token,
/// agent-api conversation id)`. The last is the surface store's key, read off the presented token.
async fn conversation(edge: &axum::Router, visitor: &str) -> (String, String, String, String) {
    let (s, b) = send(
        edge,
        edge_post(
            "/api/webchat/sessions",
            json!({"widget_key": "wk_test"}),
            None,
        ),
    )
    .await;
    assert_eq!(s, StatusCode::CREATED, "{b}");
    let session = b["session_token"].as_str().unwrap().to_string();
    let (s, b) = send(
        edge,
        edge_post(
            "/api/webchat/messages",
            json!({
                "widget_key": "wk_test", "visitor_id": visitor,
                "message_id": format!("m-{}", Uuid::new_v4()),
                "messages": [{"role": "user", "text": "hello"}],
            }),
            Some(&session),
        ),
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{b}");
    let wire = b["conversation_id"].as_str().unwrap().to_string();
    let token = b["token"].as_str().unwrap().to_string();
    let core = token
        .rsplit_once('.')
        .unwrap()
        .0
        .rsplit_once('~')
        .unwrap()
        .0
        .to_string();
    (session, wire, token, core)
}

/// A fresh ISO-8601 timestamp for a card action (the edge refuses stale/future/missing ones).
fn action_ts() -> String {
    chrono::Utc::now().to_rfc3339()
}

/// Send one request to the edge and keep the status, headers and JSON body.
async fn edge_raw(edge: &axum::Router, req: Request<Body>) -> (StatusCode, HeaderMap, Value) {
    let r = edge.clone().oneshot(req).await.unwrap();
    let (s, h) = (r.status(), r.headers().clone());
    let bytes = r.into_body().collect().await.unwrap().to_bytes();
    (s, h, serde_json::from_slice(&bytes).unwrap_or(Value::Null))
}

/// A visitor GET (widget Origin + session Bearer) to `path`, with the status, headers and JSON body.
async fn edge_get(edge: &axum::Router, path: &str, bearer: &str) -> (StatusCode, HeaderMap, Value) {
    edge_raw(
        edge,
        Request::get(path)
            .header("origin", "https://chat.nonagentic.ai")
            .header("authorization", format!("Bearer {bearer}"))
            .body(Body::empty())
            .unwrap(),
    )
    .await
}

/// The stored lines of one core conversation, oldest first.
async fn stored_lines(c: &Ctx, conv: &str) -> Vec<String> {
    sqlx::query_scalar(
        "SELECT role || ':' || text FROM conversation_message \
          WHERE conversation_id = $1 ORDER BY at_ms, message_id",
    )
    .bind(conv)
    .fetch_all(&c.e.owner)
    .await
    .unwrap()
}

/// EDGE-01: a fresh anonymous session presenting another session's conversation id + token is refused 401
/// `session_invalid`; nothing is stored in the victim conversation and its history is unchanged.
#[tokio::test]
async fn webchat_fresh_session_cannot_take_over_another_sessions_conversation() {
    let c = conv::setup_runtime(redis_env::api_vars("ci-wc-edge-01a").await).await;
    let edge = edge_and_core(&c).await;
    let (session_b, wire_b, token_b, core_b) = conversation(&edge, "v-edge01-victim").await;
    let history_path = format!("/api/webchat/conversations/{wire_b}/messages?token={token_b}");
    let (s, _h, before) = edge_get(&edge, &history_path, &session_b).await;
    assert_eq!(s, StatusCode::OK, "{before}");
    let lines_before = stored_lines(&c, &core_b).await;
    // the attacker opens their own anonymous session (no conversation yet)
    let (s, _h, sb) = edge_raw(
        &edge,
        edge_post(
            "/api/webchat/sessions",
            json!({"widget_key": "wk_test"}),
            None,
        ),
    )
    .await;
    assert_eq!(s, StatusCode::CREATED, "{sb}");
    let session_x = sb["session_token"].as_str().unwrap().to_string();
    // X presents B's conversation id + token on POST /messages
    let (s, _h, r) = edge_raw(
        &edge,
        edge_post(
            "/api/webchat/messages",
            json!({
                "widget_key": "wk_test", "visitor_id": "v-edge01-attacker",
                "message_id": format!("m-{}", Uuid::new_v4()),
                "conversation_id": wire_b, "token": token_b,
                "messages": [{"role": "user", "text": "PT-MARKER-CROSS-FRESH"}],
            }),
            Some(&session_x),
        ),
    )
    .await;
    assert_eq!(
        (s, code(&r)),
        (StatusCode::UNAUTHORIZED, "session_invalid"),
        "{r}"
    );
    // the stream form is refused before any stream opens too
    let (s, _h, r) = edge_raw(
        &edge,
        edge_post(
            "/api/webchat/messages",
            json!({
                "widget_key": "wk_test", "visitor_id": "v-edge01-attacker",
                "message_id": format!("m-{}", Uuid::new_v4()),
                "conversation_id": wire_b, "token": token_b, "stream": true,
                "messages": [{"role": "user", "text": "PT-MARKER-CROSS-STREAM"}],
            }),
            Some(&session_x),
        ),
    )
    .await;
    assert_eq!(
        (s, code(&r)),
        (StatusCode::UNAUTHORIZED, "session_invalid"),
        "{r}"
    );
    // no message stored, the fresh session stays unbound, and B's history reads back unchanged
    assert_eq!(
        stored_lines(&c, &core_b).await,
        lines_before,
        "the attack stored nothing in the victim conversation"
    );
    let sid_x = session_x.split('.').next().unwrap();
    let bound: Option<String> =
        sqlx::query_scalar("SELECT conversation_id FROM web_chat_session WHERE id = $1::uuid")
            .bind(sid_x)
            .fetch_one(&c.e.owner)
            .await
            .unwrap();
    assert_eq!(bound, None, "the fresh session stayed unbound");
    let (s, _h, after) = edge_get(&edge, &history_path, &session_b).await;
    assert_eq!(s, StatusCode::OK, "{after}");
    assert_eq!(
        after["messages"], before["messages"],
        "victim history changed"
    );
    // the attacker session cannot read the victim conversation either
    let (s, _h, r) = edge_get(&edge, &history_path, &session_x).await;
    assert_eq!(
        (s, code(&r)),
        (StatusCode::UNAUTHORIZED, "session_invalid"),
        "{r}"
    );
}

/// EDGE-01 (second facet): a session that owns its conversation presenting another session's conversation id +
/// token is refused; it is never redirected into its own conversation and no aliasing token is minted.
#[tokio::test]
async fn webchat_session_with_a_conversation_cannot_adopt_another_sessions_conversation() {
    let c = conv::setup_runtime(redis_env::api_vars("ci-wc-edge-01b").await).await;
    let edge = edge_and_core(&c).await;
    let (session_a, wire_a, token_a, core_a) = conversation(&edge, "v-edge01-a").await;
    let (_session_b, wire_b, token_b, core_b) = conversation(&edge, "v-edge01-b").await;
    let lines_a_before = stored_lines(&c, &core_a).await;
    let lines_b_before = stored_lines(&c, &core_b).await;
    let (s, _h, r) = edge_raw(
        &edge,
        edge_post(
            "/api/webchat/messages",
            json!({
                "widget_key": "wk_test", "visitor_id": "v-edge01-a",
                "message_id": format!("m-{}", Uuid::new_v4()),
                "conversation_id": wire_b, "token": token_b,
                "messages": [{"role": "user", "text": "PT-MARKER-CROSS-A"}],
            }),
            Some(&session_a),
        ),
    )
    .await;
    assert_eq!(
        (s, code(&r)),
        (StatusCode::UNAUTHORIZED, "session_invalid"),
        "{r}"
    );
    assert!(
        r.get("token").is_none(),
        "no token is minted on a refusal: {r}"
    );
    assert_eq!(
        stored_lines(&c, &core_a).await,
        lines_a_before,
        "A's conversation is unchanged (no silent redirect)"
    );
    assert_eq!(
        stored_lines(&c, &core_b).await,
        lines_b_before,
        "B's conversation is unchanged"
    );
    // A's own conversation still works with its own token, and keeps the same token
    let (s, _h, ok) = edge_raw(
        &edge,
        edge_post(
            "/api/webchat/messages",
            json!({
                "widget_key": "wk_test", "visitor_id": "v-edge01-a",
                "message_id": format!("m-{}", Uuid::new_v4()),
                "conversation_id": wire_a, "token": token_a,
                "messages": [{"role": "user", "text": "hello again"}],
            }),
            Some(&session_a),
        ),
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{ok}");
    assert_eq!(ok["conversation_id"].as_str(), Some(wire_a.as_str()));
    assert_eq!(
        ok["token"].as_str(),
        Some(token_a.as_str()),
        "the same conversation token is reissued"
    );
    let lines_a = stored_lines(&c, &core_a).await;
    assert!(
        lines_a.iter().any(|l| l == "customer:hello again"),
        "A's own turn landed in A: {lines_a:?}"
    );
    assert!(
        !stored_lines(&c, &core_b)
            .await
            .iter()
            .any(|l| l.contains("hello again") || l.contains("PT-MARKER-CROSS-A")),
        "B's conversation is untouched"
    );
}

/// EDGE-02: the visitor history's `csat` object never carries the internal `case_id`; it keeps state, rating, open.
#[tokio::test]
async fn webchat_history_never_exposes_the_internal_case_id() {
    let c = conv::setup_runtime(redis_env::api_vars("ci-wc-edge-02").await).await;
    let edge = edge_and_core(&c).await;
    let (session, wire, token, core) = conversation(&edge, "v-edge02-csat").await;
    let env: String = sqlx::query_scalar("SELECT env FROM conversation WHERE conversation_id = $1")
        .bind(&core)
        .fetch_one(&c.e.owner)
        .await
        .unwrap();
    let draft_rev: Option<i64> = (env == "test").then_some(0);
    sqlx::query(
        "INSERT INTO agent_case (tenant_id, job_id, case_id, conversation_id, channel, env, draft_rev, status) \
         VALUES ($1, $2, 'CS-400', $3, 'web_chat', $4, $5, 'resolved')",
    )
    .bind(c.t)
    .bind(c.job)
    .bind(&core)
    .bind(&env)
    .bind(draft_rev)
    .execute(&c.e.owner)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO case_csat (tenant_id, job_id, case_id, conversation_id, channel, env, draft_rev, state, asked_at) \
         VALUES ($1, $2, 'CS-400', $3, 'web_chat', $4, $5, 'asked', now())",
    )
    .bind(c.t)
    .bind(c.job)
    .bind(&core)
    .bind(&env)
    .bind(draft_rev)
    .execute(&c.e.owner)
    .await
    .unwrap();
    let path = format!("/api/webchat/conversations/{wire}/messages?token={token}");
    let (s, _h, b) = edge_get(&edge, &path, &session).await;
    assert_eq!(s, StatusCode::OK, "{b}");
    let csat = &b["csat"];
    assert!(csat.is_object(), "csat present: {b}");
    assert!(
        csat.get("case_id").is_none(),
        "internal case id leaked: {b}"
    );
    assert!(!b.to_string().contains("CS-400"), "case id leaked: {b}");
    assert_eq!(csat["state"], "asked", "{b}");
    assert_eq!(csat["rating"], Value::Null, "{b}");
    assert_eq!(csat["open"], true, "{b}");
    // the internal history read drops it as well
    let (s, internal) = c
        .internal_get(&format!(
            "/api/internal/channel/conversations/{core}/messages?tenant={}&job_id={}&binding_id={}&after_ms=0",
            c.t, c.job, c.wc
        ))
        .await;
    assert_eq!(s, StatusCode::OK, "{internal}");
    assert!(internal["csat"].get("case_id").is_none(), "{internal}");
    assert_eq!(internal["csat"]["state"], "asked", "{internal}");
    assert_eq!(internal["csat"]["open"], true, "{internal}");
}

/// EDGE-03: visitor JSON responses (session, message answer, history) are never cacheable; the existing CORS
/// headers stay.
#[tokio::test]
async fn webchat_visitor_json_responses_forbid_caching() {
    let c = conv::setup_runtime(redis_env::api_vars("ci-wc-edge-03").await).await;
    let edge = edge_and_core(&c).await;
    let no_store = |h: &HeaderMap, what: &str| {
        let v = h
            .get("cache-control")
            .and_then(|v| v.to_str().ok())
            .unwrap_or("");
        assert!(v.contains("no-store"), "{what}: cache-control {v:?}");
        assert_eq!(
            h.get("access-control-allow-origin")
                .and_then(|v| v.to_str().ok()),
            Some("https://chat.nonagentic.ai"),
            "{what}: CORS origin kept"
        );
        assert!(
            h.get("vary")
                .and_then(|v| v.to_str().ok())
                .is_some_and(|v| v.contains("Origin")),
            "{what}: Vary: Origin kept"
        );
    };
    let (s, h, b) = edge_raw(
        &edge,
        edge_post(
            "/api/webchat/sessions",
            json!({"widget_key": "wk_test"}),
            None,
        ),
    )
    .await;
    assert_eq!(s, StatusCode::CREATED, "{b}");
    no_store(&h, "session");
    let session = b["session_token"].as_str().unwrap().to_string();
    let (s, h, b) = edge_raw(
        &edge,
        edge_post(
            "/api/webchat/messages",
            json!({
                "widget_key": "wk_test", "visitor_id": "v-edge03",
                "message_id": format!("m-{}", Uuid::new_v4()),
                "messages": [{"role": "user", "text": "hello"}],
            }),
            Some(&session),
        ),
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{b}");
    no_store(&h, "messages JSON answer");
    let wire = b["conversation_id"].as_str().unwrap();
    let token = b["token"].as_str().unwrap();
    let (s, h, b) = edge_get(
        &edge,
        &format!("/api/webchat/conversations/{wire}/messages?token={token}"),
        &session,
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{b}");
    no_store(&h, "history");
}

/// A stored surface whose button declares `book_call`.
async fn put_surface(c: &Ctx, conversation: &str) {
    let ops = json!([{"createSurface": {
        "surfaceId": "card", "catalogId": agent_api::interaction::a2ui::CATALOG, "data": {},
        "components": [
            {"id": "root", "component": "Column", "children": ["btn"]},
            {"id": "btn", "component": "Button", "child": "label",
             "action": {"event": {"name": "book_call"}}},
            {"id": "label", "component": "Text", "text": "Book"}
        ]
    }}]);
    sqlx::query(
        "INSERT INTO conversation_surface (tenant_id, job_id, conversation_id, surface_id, operations) \
         VALUES ($1, $2, $3, 'card', $4) \
         ON CONFLICT (tenant_id, job_id, conversation_id, surface_id) DO UPDATE SET operations = EXCLUDED.operations",
    )
    .bind(c.t)
    .bind(c.job)
    .bind(conversation)
    .bind(ops)
    .execute(&c.e.owner)
    .await
    .unwrap();
}

/// @verify=site-surface-frame: a surface arrives as its own frame kind
/// @verify=site-stream-replay: a reconnect replays the frames after the cursor
/// The customer stream replays the deliveries stored after the `Last-Event-ID` and nothing earlier.
#[tokio::test]
async fn web_presence_stream_replays_after_the_cursor() {
    let c = conv::setup().await;
    let (conv, case) = c.customer_case("wc-1", "m1", "Hello").await;
    let mut ids = Vec::new();
    for (n, ms) in ["reply one", "reply two", "reply three"]
        .iter()
        .zip(1..=3i64)
    {
        let id: Uuid = sqlx::query_scalar(
            "INSERT INTO conversation_message \
                (tenant_id, job_id, conversation_id, role, author, text, case_id, at_ms, delivered_at) \
             VALUES ($1, $2, $3, 'staff', 'Ana', $4, $5, $6, now()) RETURNING message_id",
        )
        .bind(c.t)
        .bind(c.job)
        .bind(&conv)
        .bind(n)
        .bind(&case)
        .bind(ms)
        .fetch_one(&c.e.owner)
        .await
        .unwrap();
        ids.push(id);
    }
    let mut req = get_with(
        &stream_url(&c, &conv, c.wc),
        Some(&format!("Bearer {EDGE_KEY}")),
    );
    req.headers_mut()
        .insert("last-event-id", format!("msg/{}", ids[0]).parse().unwrap());
    let r = c.e.app.clone().oneshot(req).await.unwrap();
    assert_eq!(r.status(), StatusCode::OK);
    let mut body = r.into_body();
    let seen = read_until_matching(&mut body, |seen| seen.contains("reply three")).await;
    assert!(seen.contains("reply two"), "{seen}");
    assert!(seen.contains("reply three"), "{seen}");
    assert!(
        !seen.contains("reply one"),
        "replayed before the cursor: {seen}"
    );
    assert!(seen.contains(&format!("id: msg/{}", ids[1])), "{seen}");
}

/// @verify=site-action-accepted: a declared action becomes a turn with typed context
/// A card action with no typed text opens a turn whose text is the action's typed context.
#[tokio::test]
async fn web_presence_action_carries_its_context() {
    let c = conv::setup_runtime(redis_env::api_vars("ci-wc-action").await).await;
    let edge = edge_and_core(&c).await;
    let (session, wire, token, core) = conversation(&edge, "v-action-1").await;
    put_surface(&c, &core).await;
    let (s, b) = send(
        &edge,
        edge_post(
            "/api/webchat/messages",
            json!({
                "widget_key": "wk_test", "visitor_id": "v-action-1",
                "message_id": format!("m-{}", Uuid::new_v4()),
                "conversation_id": wire, "token": token, "messages": [],
                "action": {"surfaceId": "card", "name": "book_call",
                           "sourceComponentId": "btn", "context": {"seats": 40},
                           "timestamp": action_ts()},
            }),
            Some(&session),
        ),
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{b}");
    assert_eq!(b["status"], "answered", "{b}");
    let text: String = sqlx::query_scalar(
        "SELECT text FROM conversation_message WHERE conversation_id = $1 AND role = 'customer' \
          ORDER BY at_ms DESC, message_id DESC LIMIT 1",
    )
    .bind(&core)
    .fetch_one(&c.e.owner)
    .await
    .unwrap();
    assert!(text.starts_with("A2UI user action:\n"), "{text}");
    assert!(text.contains("\"seats\":40"), "{text}");
}

/// @verify=site-action-refused: an undeclared action is refused, not silently turned into text
/// An event the surface does not declare is refused, never turned into prose.
#[tokio::test]
async fn web_presence_action_undeclared_is_refused() {
    let c = conv::setup_runtime(redis_env::api_vars("ci-wc-action-no").await).await;
    let edge = edge_and_core(&c).await;
    let (session, wire, token, core) = conversation(&edge, "v-action-2").await;
    put_surface(&c, &core).await;
    let (s, b) = send(
        &edge,
        edge_post(
            "/api/webchat/messages",
            json!({
                "widget_key": "wk_test", "visitor_id": "v-action-2",
                "message_id": format!("m-{}", Uuid::new_v4()),
                "conversation_id": wire, "token": token, "messages": [],
                "action": {"surfaceId": "card", "name": "pay", "timestamp": action_ts()},
            }),
            Some(&session),
        ),
    )
    .await;
    assert_eq!(
        (s, code(&b)),
        (StatusCode::BAD_REQUEST, "unknown_surface_action"),
        "{b}"
    );
}

/// @verify=site-action-malformed: a malformed action is a refusal
/// A context over the bound is malformed, not a big text turn.
#[tokio::test]
async fn web_presence_action_oversized_is_refused() {
    let c = conv::setup_runtime(redis_env::api_vars("ci-wc-action-big").await).await;
    let edge = edge_and_core(&c).await;
    let (session, wire, token, _core) = conversation(&edge, "v-action-3").await;
    let (s, b) = send(
        &edge,
        edge_post(
            "/api/webchat/messages",
            json!({
                "widget_key": "wk_test", "visitor_id": "v-action-3",
                "message_id": format!("m-{}", Uuid::new_v4()),
                "conversation_id": wire, "token": token, "messages": [],
                "action": {"surfaceId": "card", "name": "book_call",
                           "context": {"blob": "x".repeat(5000)},
                           "timestamp": action_ts()},
            }),
            Some(&session),
        ),
    )
    .await;
    assert_eq!(
        (s, code(&b)),
        (StatusCode::BAD_REQUEST, "a2ui_action_malformed"),
        "{b}"
    );
}

/// @verify=site-action-foreign-surface: another conversation's surface cannot be acted on
/// A conversation cannot act on another conversation's surface.
#[tokio::test]
async fn web_presence_action_foreign_surface() {
    let c = conv::setup_runtime(redis_env::api_vars("ci-wc-action-foreign").await).await;
    let edge = edge_and_core(&c).await;
    let (_s_a, _wire_a, _token_a, core_a) = conversation(&edge, "v-action-4").await;
    put_surface(&c, &core_a).await;
    let (session_b, wire_b, token_b, _core_b) = conversation(&edge, "v-action-5").await;
    let (s, b) = send(
        &edge,
        edge_post(
            "/api/webchat/messages",
            json!({
                "widget_key": "wk_test", "visitor_id": "v-action-5",
                "message_id": format!("m-{}", Uuid::new_v4()),
                "conversation_id": wire_b, "token": token_b, "messages": [],
                "action": {"surfaceId": "card", "name": "book_call", "timestamp": action_ts()},
            }),
            Some(&session_b),
        ),
    )
    .await;
    assert_eq!(
        (s, code(&b)),
        (StatusCode::BAD_REQUEST, "unknown_surface_action"),
        "{b}"
    );
}

/// @verify=site-agui-run: one AG-UI run emits the AG-UI lifecycle
/// One AG-UI run over the same turn: the lifecycle, the stored surface replayed, the answer as one text message,
/// and exactly one terminal event, last.
#[tokio::test]
async fn web_presence_agui_run_lifecycle() {
    let c = conv::setup_runtime(redis_env::api_vars("ci-wc-agui").await).await;
    let edge = edge_and_core(&c).await;
    let (session, wire, token, core) = conversation(&edge, "v-agui-1").await;
    put_surface(&c, &core).await;
    let url = format!("/api/webchat/conversations/{wire}/agui?token={token}");
    let r = edge
        .clone()
        .oneshot({
            let mut b = edge_post(
                &url,
                json!({
                    "threadId": wire, "runId": "run-1",
                    "messages": [{"role": "user", "text": "hello"}],
                }),
                Some(&session),
            );
            b.headers_mut()
                .insert("accept", "text/event-stream".parse().unwrap());
            b
        })
        .await
        .unwrap();
    assert_eq!(r.status(), StatusCode::OK);
    let mut body = r.into_body();
    let seen = read_until_matching(&mut body, |seen| seen.contains("RUN_FINISHED")).await;
    assert!(seen.contains("\"type\":\"RUN_STARTED\""), "{seen}");
    assert!(seen.contains("\"type\":\"ACTIVITY_SNAPSHOT\""), "{seen}");
    assert!(
        seen.contains(&format!("\"messageId\":\"a2ui-surface-{wire}-card\"")),
        "{seen}"
    );
    assert!(seen.contains("\"type\":\"TEXT_MESSAGE_CONTENT\""), "{seen}");
    assert!(seen.contains("\"type\":\"TEXT_MESSAGE_END\""), "{seen}");
    let last = seen.rsplit("data: ").next().unwrap_or_default();
    assert!(last.contains("RUN_FINISHED"), "not terminal-last: {seen}");
    // public AG-UI events carry only the public `wc_…` conversation id and no internal cursor/delivery count
    assert!(
        !seen.contains("conv-"),
        "the internal conversation id leaked: {seen}"
    );
    assert!(!seen.contains(&core), "the core id leaked: {seen}");
    assert!(
        !seen.contains("\"cursor\""),
        "an internal cursor leaked: {seen}"
    );
    let events: Vec<Value> = seen
        .lines()
        .filter_map(|line| line.strip_prefix("data: "))
        .filter_map(|data| serde_json::from_str(data).ok())
        .collect();
    let snapshot = events
        .iter()
        .find(|e| e["type"] == "STATE_SNAPSHOT")
        .unwrap_or_else(|| panic!("no STATE_SNAPSHOT: {seen}"));
    assert_eq!(
        snapshot["snapshot"]["conversationId"],
        wire.as_str(),
        "snapshot conversationId is the public id: {seen}"
    );
    assert_eq!(snapshot["snapshot"]["threadId"], wire.as_str(), "{seen}");
    let finished = events
        .iter()
        .find(|e| e["type"] == "RUN_FINISHED")
        .unwrap_or_else(|| panic!("no RUN_FINISHED: {seen}"));
    assert_eq!(
        finished["result"]["conversationId"],
        wire.as_str(),
        "finished conversationId is the public id: {seen}"
    );
    assert_eq!(finished["threadId"], wire.as_str(), "{seen}");
}

/// @verify=site-agui-thread-mismatch: a run for another thread is refused
/// A run naming another thread is refused before any turn opens.
#[tokio::test]
async fn web_presence_agui_thread_mismatch() {
    let c = conv::setup_runtime(redis_env::api_vars("ci-wc-agui-thread").await).await;
    let edge = edge_and_core(&c).await;
    let (session, wire, token, _core) = conversation(&edge, "v-agui-2").await;
    let (s, b) = send(
        &edge,
        edge_post(
            &format!("/api/webchat/conversations/{wire}/agui?token={token}"),
            json!({
                "threadId": "another-thread", "runId": "run-2",
                "messages": [{"role": "user", "text": "hello"}],
            }),
            Some(&session),
        ),
    )
    .await;
    assert_eq!(
        (s, code(&b)),
        (StatusCode::BAD_REQUEST, "thread_mismatch"),
        "{b}"
    );
}

/// @verify=site-agui-token-encoded: a percent-encoded conversation token names the same conversation
/// @verify=site-agui-cors-preflight: a browser client may preflight the AG-UI route
/// A browser client may preflight the AG-UI route (a JSON POST with a bearer is not a CORS-simple request), and a
/// query re-encoded by the browser (`~` as `%7E`) still names the same conversation token.
#[tokio::test]
async fn web_presence_agui_cors_preflight_and_encoded_token() {
    let c = conv::setup_runtime(redis_env::api_vars("ci-wc-agui-cors").await).await;
    let edge = edge_and_core(&c).await;
    let (session, wire, token, core) = conversation(&edge, "v-agui-3").await;
    put_surface(&c, &core).await;
    let r = edge
        .clone()
        .oneshot(
            Request::builder()
                .method("OPTIONS")
                .uri(format!(
                    "/api/webchat/conversations/{wire}/agui?token={token}"
                ))
                .header("origin", "https://chat.nonagentic.ai")
                .header("access-control-request-method", "POST")
                .header(
                    "access-control-request-headers",
                    "authorization, content-type",
                )
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(r.status(), StatusCode::NO_CONTENT);
    assert_eq!(
        r.headers()
            .get("access-control-allow-origin")
            .and_then(|v| v.to_str().ok()),
        Some("https://chat.nonagentic.ai")
    );
    let allow_headers = r
        .headers()
        .get("access-control-allow-headers")
        .and_then(|v| v.to_str().ok())
        .unwrap_or_default();
    assert!(
        ["authorization", "content-type", webchat::TOKEN_HEADER]
            .iter()
            .all(|h| allow_headers.split(", ").any(|a| a == *h)),
        "{allow_headers}"
    );
    let encoded = token.replace('~', "%7E");
    assert_ne!(
        encoded, token,
        "the conversation token carries the binding id after ~"
    );
    let r = edge
        .clone()
        .oneshot({
            let mut b = edge_post(
                &format!("/api/webchat/conversations/{wire}/agui?token={encoded}"),
                json!({
                    "threadId": wire, "runId": "run-3",
                    "messages": [{"role": "user", "text": "hello"}],
                }),
                Some(&session),
            );
            b.headers_mut()
                .insert("accept", "text/event-stream".parse().unwrap());
            b
        })
        .await
        .unwrap();
    assert_eq!(r.status(), StatusCode::OK);
    let mut body = r.into_body();
    let seen = read_until_matching(&mut body, |seen| seen.contains("RUN_FINISHED")).await;
    assert!(seen.contains("\"type\":\"RUN_FINISHED\""), "{seen}");
}

/// History, events and attachments are fetched by the widget with `fetch`, so the GET routes preflight like the POST
/// routes.
#[tokio::test]
async fn web_presence_history_and_events_cors_preflight() {
    let c = conv::setup_runtime(redis_env::api_vars("ci-wc-cors-get").await).await;
    let edge = edge_and_core(&c).await;
    let (_session, wire, _token, _core) = conversation(&edge, "v-cors-get-1").await;
    for path in [
        format!("/api/webchat/conversations/{wire}/messages"),
        format!("/api/webchat/conversations/{wire}/events"),
        format!(
            "/api/webchat/conversations/{wire}/attachments/{}",
            Uuid::new_v4()
        ),
    ] {
        let r = edge
            .clone()
            .oneshot(
                Request::builder()
                    .method("OPTIONS")
                    .uri(&path)
                    .header("origin", "https://chat.nonagentic.ai")
                    .header("access-control-request-method", "GET")
                    .header(
                        "access-control-request-headers",
                        "authorization, content-type",
                    )
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(r.status(), StatusCode::NO_CONTENT, "{path}");
        assert_eq!(
            r.headers()
                .get("access-control-allow-origin")
                .and_then(|v| v.to_str().ok()),
            Some("https://chat.nonagentic.ai"),
            "{path}"
        );
        let allow_headers = r
            .headers()
            .get("access-control-allow-headers")
            .and_then(|v| v.to_str().ok())
            .unwrap_or_default();
        assert!(
            ["authorization", "content-type", webchat::TOKEN_HEADER]
                .iter()
                .all(|h| allow_headers.split(", ").any(|a| a == *h)),
            "{path}: {allow_headers}"
        );
        let methods = r
            .headers()
            .get("access-control-allow-methods")
            .and_then(|v| v.to_str().ok())
            .unwrap_or_default();
        assert!(methods.contains("GET"), "{path}: {methods}");
    }
}

/// The conversation token in its request header opens history, events and AG-UI without a query; a header decides
/// alone, whatever `?token=` says; the query form still works without it.
#[tokio::test]
async fn webchat_conversation_token_rides_in_the_header() {
    let c = conv::setup_runtime(redis_env::api_vars("ci-wc-token-header").await).await;
    let edge = edge_and_core(&c).await;
    let (session, wire, token, _core) = conversation(&edge, "v-token-header-1").await;
    let base = format!("/api/webchat/conversations/{wire}");
    let request = |route: &str, query: &str, header: Option<&str>| {
        let url = format!("{base}/{route}{query}");
        let mut r = if route == "agui" {
            edge_post(
                &url,
                json!({"threadId": wire, "messages": [{"role": "user", "text": "hello"}]}),
                Some(&session),
            )
        } else {
            Request::get(&url)
                .header("origin", "https://chat.nonagentic.ai")
                .header("authorization", format!("Bearer {session}"))
                .body(Body::empty())
                .unwrap()
        };
        if let Some(h) = header {
            r.headers_mut()
                .insert(webchat::TOKEN_HEADER, h.parse().unwrap());
        }
        r
    };
    let good = format!("?token={token}");
    for route in ["messages", "events", "agui"] {
        // the SSE bodies are long-lived: only the status is read, and dropping the response closes the stream
        for (query, header) in [
            ("", Some(token.as_str())),
            ("?token=wrong", Some(token.as_str())),
            (good.as_str(), None),
        ] {
            let r = edge
                .clone()
                .oneshot(request(route, query, header))
                .await
                .unwrap();
            assert_eq!(r.status(), StatusCode::OK, "{route} {query} {header:?}");
        }
        for (query, header) in [
            ("", Some("wrong")),
            (good.as_str(), Some("wrong")),
            (good.as_str(), Some("")),
            ("", None),
        ] {
            let (s, _, b) = edge_raw(&edge, request(route, query, header)).await;
            assert_eq!(
                (s, code(&b)),
                (StatusCode::FORBIDDEN, "invalid_token"),
                "{route} {query} {header:?}"
            );
        }
    }
}

/// A standard AG-UI `RunAgentInput` (string/parts content, state, tools, context, forwardedProps) runs; the state
/// snapshot carries the real conversation/surface/action data and `STATE` echoes the client state; an absent
/// session locale is filled from the request's `Accept-Language` header.
#[tokio::test]
async fn web_presence_agui_standard_run_input_and_state_snapshot() {
    let c = conv::setup_runtime(redis_env::api_vars("ci-wc-agui-std").await).await;
    sqlx::query("UPDATE jobs SET languages = $2 WHERE id = $1")
        .bind(c.job)
        .bind(vec![
            "en".to_string(),
            "nl".to_string(),
            "de".to_string(),
            "fr".to_string(),
        ])
        .execute(&c.e.owner)
        .await
        .unwrap();
    let edge = edge_and_core(&c).await;
    let (session, wire, token, core) = conversation(&edge, "v-agui-std-1").await;
    put_surface(&c, &core).await;
    let sid = session.split('.').next().unwrap().to_string();
    sqlx::query("UPDATE web_chat_session SET locale = NULL WHERE id = $1::uuid")
        .bind(&sid)
        .execute(&c.e.owner)
        .await
        .unwrap();
    let url = format!("/api/webchat/conversations/{wire}/agui?token={token}");
    let mut request = edge_post(
        &url,
        json!({
            "threadId": wire, "runId": "run-std",
            "messages": [{"id": "u1", "role": "user",
                          "content": [{"type": "text", "text": "hello"}]}],
            "state": {"page": "home"}, "tools": [], "context": [], "forwardedProps": {}
        }),
        Some(&session),
    );
    request.headers_mut().insert(
        "accept-language",
        "nl-NL,nl;q=0.9,en;q=0.5".parse().unwrap(),
    );
    request
        .headers_mut()
        .insert("accept", "text/event-stream".parse().unwrap());
    let r = edge.clone().oneshot(request).await.unwrap();
    assert_eq!(r.status(), StatusCode::OK);
    let mut body = r.into_body();
    let seen = read_until_matching(&mut body, |seen| seen.contains("RUN_FINISHED")).await;
    assert!(seen.contains("\"type\":\"RUN_STARTED\""), "{seen}");
    assert!(seen.contains("\"type\":\"STATE_SNAPSHOT\""), "{seen}");
    assert!(seen.contains("\"type\":\"TEXT_MESSAGE_CONTENT\""), "{seen}");
    assert!(seen.contains("\"type\":\"TEXT_MESSAGE_END\""), "{seen}");
    assert!(seen.contains("\"messageId\":\"msg-run-std\""), "{seen}");
    assert!(
        seen.contains(&format!("\"conversationId\":\"{wire}\"")),
        "public conversation id in the snapshot: {seen}"
    );
    assert!(
        !seen.contains(&core),
        "internal conversation id leaked: {seen}"
    );
    assert!(
        !seen.contains("\"cursor\""),
        "internal cursor leaked: {seen}"
    );
    assert!(seen.contains("\"surfaceIds\":[\"card\"]"), "{seen}");
    assert!(
        seen.contains("\"name\":\"book_call\"") && seen.contains("\"surfaceId\":\"card\""),
        "{seen}"
    );
    assert!(seen.contains("\"state\":{\"page\":\"home\"}"), "{seen}");
    let last = seen.rsplit("data: ").next().unwrap_or_default();
    assert!(last.contains("RUN_FINISHED"), "not terminal-last: {seen}");
    let stored: Option<String> =
        sqlx::query_scalar("SELECT locale FROM web_chat_session WHERE id = $1::uuid")
            .bind(&sid)
            .fetch_one(&c.e.owner)
            .await
            .unwrap();
    assert_eq!(
        stored.as_deref(),
        Some("nl"),
        "Accept-Language fills an absent session locale"
    );
}

/// A turn that fails after the run opened streams a terminal `RUN_ERROR` event instead of only an HTTP error.
#[tokio::test]
async fn web_presence_agui_turn_failure_is_a_run_error_event() {
    let c = conv::setup_runtime(redis_env::api_vars("ci-wc-agui-error").await).await;
    let edge = edge_and_core(&c).await;
    let (session, wire, token, core) = conversation(&edge, "v-agui-err-1").await;
    // the edge cache still names the binding, so the pre-turn checks pass and core refuses the turn itself
    sqlx::query("UPDATE connector_bindings SET enabled = false WHERE id = $1")
        .bind(c.wc)
        .execute(&c.e.owner)
        .await
        .unwrap();
    let url = format!("/api/webchat/conversations/{wire}/agui?token={token}");
    let mut request = edge_post(
        &url,
        json!({
            "threadId": wire, "runId": "run-error",
            "messages": [{"role": "user", "text": "hello"}]
        }),
        Some(&session),
    );
    request
        .headers_mut()
        .insert("accept", "text/event-stream".parse().unwrap());
    let r = edge.clone().oneshot(request).await.unwrap();
    assert_eq!(r.status(), StatusCode::OK, "run errors are SSE events");
    let mut body = r.into_body();
    let seen = read_until_matching(&mut body, |seen| seen.contains("RUN_ERROR")).await;
    assert!(seen.contains("\"type\":\"RUN_ERROR\""), "{seen}");
    assert!(
        seen.contains("\"message\":\"assistant_unavailable\""),
        "{seen}"
    );
    assert!(seen.contains("\"code\":\"upstream_error\""), "{seen}");
    assert!(!seen.contains("\"type\":\"RUN_FINISHED\""), "{seen}");
    // even an error run exposes only the public conversation id
    assert!(
        seen.contains(&format!("\"conversationId\":\"{wire}\"")),
        "{seen}"
    );
    assert!(!seen.contains(&core), "the core id leaked: {seen}");
    assert!(
        !seen.contains("conv-"),
        "an internal conv id leaked: {seen}"
    );
}

/// A session locale is validated against the job's served languages, with Accept-Language and the job primary as
/// fallbacks, and the resume (session-state) path echoes the stored locale.
#[tokio::test]
async fn webchat_session_resolves_locale_against_served_languages() {
    let c = conv::setup_runtime(redis_env::api_vars("ci-wc-locale").await).await;
    let edge = edge_and_core(&c).await;
    sqlx::query("UPDATE jobs SET languages = $2 WHERE id = $1")
        .bind(c.job)
        .bind(vec![
            "en".to_string(),
            "nl".to_string(),
            "de".to_string(),
            "fr".to_string(),
        ])
        .execute(&c.e.owner)
        .await
        .unwrap();
    let (s, b) = send(
        &edge,
        edge_post(
            "/api/webchat/sessions",
            json!({"widget_key": "wk_test", "locale": "de-DE"}),
            None,
        ),
    )
    .await;
    assert_eq!(s, StatusCode::CREATED, "{b}");
    assert_eq!(b["locale"], "de");
    let token = b["session_token"].as_str().unwrap().to_string();
    let sid = token.split('.').next().unwrap().to_string();
    let stored: Option<String> =
        sqlx::query_scalar("SELECT locale FROM web_chat_session WHERE id = $1::uuid")
            .bind(&sid)
            .fetch_one(&c.e.owner)
            .await
            .unwrap();
    assert_eq!(stored.as_deref(), Some("de"));

    let mut req = edge_post(
        "/api/webchat/sessions",
        json!({"widget_key": "wk_test"}),
        None,
    );
    req.headers_mut().insert(
        "accept-language",
        "fr-CA,fr;q=0.9,en;q=0.5".parse().unwrap(),
    );
    let (s, b) = send(&edge, req).await;
    assert_eq!(s, StatusCode::CREATED, "{b}");
    assert_eq!(b["locale"], "fr");

    let mut req = edge_post(
        "/api/webchat/sessions",
        json!({"widget_key": "wk_test", "locale": "es"}),
        None,
    );
    req.headers_mut()
        .insert("accept-language", "nl-NL,nl;q=0.9".parse().unwrap());
    let (s, b) = send(&edge, req).await;
    assert_eq!(s, StatusCode::CREATED, "{b}");
    assert_eq!(b["locale"], "nl");

    let (s, b) = send(
        &edge,
        edge_post(
            "/api/webchat/sessions",
            json!({"widget_key": "wk_test", "session": token}),
            None,
        ),
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{b}");
    assert_eq!(b["locale"], "de");
}

/// A message carries Accept-Language into core, which fills a session row that has no stored locale yet.
#[tokio::test]
async fn webchat_message_accept_language_fills_an_absent_session_locale() {
    let c = conv::setup_runtime(redis_env::api_vars("ci-wc-msg-locale").await).await;
    sqlx::query("UPDATE jobs SET languages = $2 WHERE id = $1")
        .bind(c.job)
        .bind(vec!["en".to_string(), "de".to_string(), "fr".to_string()])
        .execute(&c.e.owner)
        .await
        .unwrap();
    let edge = edge_and_core(&c).await;
    let (session, wire, token, _core) = conversation(&edge, "v-locale-msg-1").await;
    let sid = session.split('.').next().unwrap().to_string();
    sqlx::query("UPDATE web_chat_session SET locale = NULL WHERE id = $1::uuid")
        .bind(&sid)
        .execute(&c.e.owner)
        .await
        .unwrap();
    let mut req = edge_post(
        "/api/webchat/messages",
        json!({
            "widget_key": "wk_test", "visitor_id": "v-locale-msg-1",
            "message_id": format!("m-{}", Uuid::new_v4()),
            "conversation_id": wire, "token": token,
            "messages": [{"role": "user", "text": "hallo"}]
        }),
        Some(&session),
    );
    req.headers_mut()
        .insert("accept-language", "de-DE,de;q=0.9".parse().unwrap());
    let (s, b) = send(&edge, req).await;
    assert_eq!(s, StatusCode::OK, "{b}");
    let stored: Option<String> =
        sqlx::query_scalar("SELECT locale FROM web_chat_session WHERE id = $1::uuid")
            .bind(&sid)
            .fetch_one(&c.e.owner)
            .await
            .unwrap();
    assert_eq!(stored.as_deref(), Some("de"));
}

/// Hop coverage (the path existed at `ff057585`; this is not a previous-head mutation control): a stored `reply`
/// case event with `retry_after_s: 5` is read by `RuntimeBackend.reply_retry_after` into `Outcome::Replied`,
/// returned by core's internal inbound, and relayed by the core-linked edge as the widget JSON `retry_after_s` plus
/// the HTTP `Retry-After` header.
#[tokio::test]
async fn a_stored_reply_retry_after_reaches_core_inbound_and_the_webchat_edge() {
    let c = conv::setup_runtime(redis_env::api_vars("ci-wc-retry-chain").await).await;
    let edge = edge_and_core(&c).await;
    let ip = hex::encode(<sha2::Sha256 as sha2::Digest>::digest(b"v-retry-chain-1"));
    let (sid, session) = c.session(&ip).await.expect("a webchat session opens");
    let wire = webchat::session_conversation_id(&sid);
    let (core, case_id) = c
        .customer_case(&wire, "m-retry-chain-1", "hello retry chain")
        .await;
    sqlx::query("UPDATE web_chat_session SET conversation_id = $2 WHERE id = $1::uuid")
        .bind(&sid)
        .bind(&core)
        .execute(&c.e.owner)
        .await
        .unwrap();
    // The turn is qualified and still running: no reply exists when the edge's answer call arrives.
    sqlx::query(
        "INSERT INTO case_event (tenant_id, job_id, case_id, kind, body) VALUES ($1, $2, $3, 'qualified', '{}')",
    )
    .bind(c.t)
    .bind(c.job)
    .bind(&case_id)
    .execute(&c.e.owner)
    .await
    .unwrap();
    let owner = c.e.owner.clone();
    let (tenant, job) = (c.t, c.job);
    let (conv_id, case) = (core.clone(), case_id.clone());
    let finish = tokio::spawn(async move {
        tokio::time::sleep(std::time::Duration::from_millis(200)).await;
        let max_at: i64 = sqlx::query_scalar(
            "SELECT max(at_ms) FROM conversation_message WHERE tenant_id = $1 AND conversation_id = $2",
        )
        .bind(tenant)
        .bind(&conv_id)
        .fetch_one(&owner)
        .await
        .unwrap();
        let reply_id = Uuid::now_v7();
        sqlx::query(
            "INSERT INTO case_event (tenant_id, job_id, case_id, kind, body) \
             VALUES ($1, $2, $3, 'reply', $4)",
        )
        .bind(tenant)
        .bind(job)
        .bind(&case)
        .bind(json!({"message_id": reply_id.to_string(), "retry_after_s": 5}))
        .execute(&owner)
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO conversation_message \
                (tenant_id, job_id, conversation_id, message_id, role, author, text, case_id, at_ms) \
             VALUES ($1, $2, $3, $4, 'agent', 'agent', 'The image service is busy right now.', $5, $6)",
        )
        .bind(tenant)
        .bind(job)
        .bind(&conv_id)
        .bind(reply_id)
        .bind(&case)
        .bind(max_at + 10)
        .execute(&owner)
        .await
        .unwrap();
    });
    let req = edge_post(
        "/api/webchat/messages",
        json!({
            "widget_key": "wk_test", "visitor_id": "v-retry-chain-1",
            "message_id": "m-retry-chain-1",
            "messages": [{"role": "user", "text": "hello retry chain"}],
        }),
        Some(&session),
    );
    let r = edge.clone().oneshot(req).await.unwrap();
    finish.await.unwrap();
    assert_eq!(r.status(), StatusCode::OK);
    assert_eq!(
        r.headers().get("retry-after").and_then(|v| v.to_str().ok()),
        Some("5"),
        "the edge HTTP response carries Retry-After"
    );
    let bytes = r.into_body().collect().await.unwrap().to_bytes();
    let b: Value = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(b["status"], "answered", "{b}");
    assert_eq!(b["text"], "The image service is busy right now.", "{b}");
    assert_eq!(b["retry_after_s"], json!(5), "{b}");
}

/// The `data:` JSON of one named SSE event in an accumulated SSE body.
fn sse_frame(seen: &str, event: &str) -> Value {
    let marker = format!("event: {event}");
    seen.split("\n\n")
        .find(|block| block.lines().any(|line| line == marker.as_str()))
        .and_then(|block| block.lines().find_map(|line| line.strip_prefix("data: ")))
        .map(|data| serde_json::from_str(data).expect("json frame"))
        .unwrap_or_else(|| panic!("no {event} frame in {seen}"))
}

/// Core-linked `stream: true` on the public edge: the answer is SSE (`: connected`, `delta`, `done` with
/// conversation_id + token); the next message presents them and streams on the same conversation. A refused
/// session is still HTTP 401 JSON before any stream opens (not a 200 with an error frame).
#[tokio::test]
async fn a_core_webchat_message_streams_sse_and_keeps_its_conversation() {
    let c = conv::setup_runtime(redis_env::api_vars("ci-wc-post-stream").await).await;
    let edge = edge_and_core(&c).await;
    let unknown = format!("{}.bm90LWEtc2Vzc2lvbg", Uuid::new_v4());
    let (s, b) = send(
        &edge,
        edge_post(
            "/api/webchat/messages",
            json!({
                "widget_key": "wk_test", "visitor_id": "v-stream-bad",
                "message_id": format!("m-{}", Uuid::new_v4()),
                "messages": [{"role": "user", "text": "hello"}],
                "stream": true,
            }),
            Some(&unknown),
        ),
    )
    .await;
    assert_eq!(
        (s, code(&b)),
        (StatusCode::UNAUTHORIZED, "session_invalid"),
        "{b}"
    );
    let (s, b) = send(
        &edge,
        edge_post(
            "/api/webchat/sessions",
            json!({"widget_key": "wk_test"}),
            None,
        ),
    )
    .await;
    assert_eq!(s, StatusCode::CREATED, "{b}");
    let session = b["session_token"].as_str().unwrap().to_string();
    let body = |conv: Option<&str>, token: Option<&str>| {
        let mut v = json!({
            "widget_key": "wk_test", "visitor_id": "v-stream-1",
            "message_id": format!("m-{}", Uuid::new_v4()),
            "messages": [{"role": "user", "text": "hello streamed"}],
            "stream": true,
        });
        if let Some(c) = conv {
            v["conversation_id"] = json!(c);
        }
        if let Some(t) = token {
            v["token"] = json!(t);
        }
        v
    };
    let r = edge
        .clone()
        .oneshot(edge_post(
            "/api/webchat/messages",
            body(None, None),
            Some(&session),
        ))
        .await
        .unwrap();
    assert_eq!(r.status(), StatusCode::OK);
    assert_eq!(
        r.headers()
            .get("content-type")
            .and_then(|v| v.to_str().ok()),
        Some("text/event-stream")
    );
    let bytes = r.into_body().collect().await.unwrap().to_bytes();
    let seen = String::from_utf8_lossy(&bytes);
    assert!(seen.contains(": connected"), "{seen}");
    assert!(seen.contains("event: delta"), "{seen}");
    let done = sse_frame(&seen, "done");
    assert_eq!(done["status"], "answered", "{done}");
    let conv = done["conversation_id"]
        .as_str()
        .expect("conversation_id on done")
        .to_string();
    let token = done["token"].as_str().expect("token on done").to_string();
    assert!(conv.starts_with("wc_"), "{conv}");
    let r = edge
        .oneshot(edge_post(
            "/api/webchat/messages",
            body(Some(&conv), Some(&token)),
            Some(&session),
        ))
        .await
        .unwrap();
    assert_eq!(r.status(), StatusCode::OK);
    let bytes = r.into_body().collect().await.unwrap().to_bytes();
    let seen = String::from_utf8_lossy(&bytes);
    let done = sse_frame(&seen, "done");
    assert_eq!(done["conversation_id"], conv.as_str(), "{done}");
    assert_eq!(done["token"], token.as_str(), "{done}");
}

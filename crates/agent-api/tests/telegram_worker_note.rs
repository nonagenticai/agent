//! `POST /internal/worker-note` (SW-11, issue #275 follow-up): the edge route serves any WORKER kind — a helpdesk
//! ticket comment and now a Telegram handover topic — by the binding's own kind, still requiring the binding to be
//! a worker binding of the request's tenant and job and the thread's channel to be that kind. The edge is DB-less:
//! a fake Bot API stands in for Telegram and a real `TelegramWorker` bound to a Telegram worker binding posts into
//! the topic.
use crate::common;

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};

use agent_api::channels::bindings::{Binding, BindingStore};
use agent_api::channels::core::{CoreLink, InternalKey};
use agent_api::channels::telegram::TelegramConfig;
use agent_api::channels::telegram_worker::TelegramWorker;
use agent_api::channels::{ChannelKind, EdgeState, Registry, Side, router};
use agent_api::interaction::{Scope, Unconfigured};
use axum::http::StatusCode;
use axum::routing::post;
use axum::{Json, Router};
use common::conv::EDGE_KEY;
use common::send;
use serde_json::{Value, json};
use uuid::Uuid;

const TOKEN: &str = "123456789:test-not-a-real-bot-token-000000";
const SECRET: &str = "test-webhook-secret-0001";
const CHAT: &str = "-1004368404922";

/// A fake Bot API: records every `sendMessage` body and answers `ok`.
async fn fake_bot() -> (String, Arc<Mutex<Vec<(String, Value)>>>) {
    let calls = Arc::new(Mutex::new(Vec::new()));
    let seen = calls.clone();
    let app = Router::new().route(
        "/{bot}/{method}",
        post(
            move |axum::extract::Path((_bot, method)): axum::extract::Path<(String, String)>,
                  Json(body): Json<Value>| {
                let seen = seen.clone();
                async move {
                    seen.lock().unwrap().push((method, body));
                    Json(json!({"ok": true, "result": {"message_id": 5}}))
                }
            },
        ),
    );
    let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = l.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(l, app).await.unwrap() });
    (format!("http://{addr}"), calls)
}

fn worker_binding(id: u128, tenant: Uuid, job: Uuid) -> Binding {
    Binding {
        id: Some(Uuid::from_u128(id)),
        kind: ChannelKind::Telegram,
        side: Side::Worker,
        external_id: "123456789".into(),
        scope: Scope {
            tenant,
            job_id: job,
            job_key: "j1".into(),
        },
        env: "prod".into(),
        settings: json!({
            "chat_id": CHAT,
            "staff": {"7619636015": "agent@alpha.example"},
        }),
        credential: Some(BTreeMap::from([
            ("bot_token".to_string(), TOKEN.to_string()),
            ("webhook_secret".to_string(), SECRET.to_string()),
        ])),
    }
}

fn note_body(tenant: Uuid, job: Uuid, binding: Uuid, thread_channel: &str, text: &str) -> Value {
    json!({
        "tenant": tenant,
        "job_id": job,
        "binding_id": binding,
        "thread": {
            "channel": thread_channel,
            "id": format!("{CHAT}:77"),
            "route": {"chat_id": CHAT, "message_thread_id": "77"},
        },
        "text": text,
        "check_first": false,
    })
}

#[tokio::test]
async fn the_worker_note_route_posts_into_a_telegram_topic_by_the_bindings_own_kind() {
    let (base, calls) = fake_bot().await;
    let tenant = Uuid::from_u128(100);
    let job = Uuid::from_u128(200);
    let tw = worker_binding(1, tenant, job);
    let tw_id = tw.id.unwrap();
    // a telegram customer binding, a helpdesk worker binding, another job's telegram worker binding and another
    // tenant's: none of them may take this request
    let customer = Binding {
        id: Some(Uuid::from_u128(2)),
        side: Side::Customer,
        external_id: "987654321".into(),
        ..tw.clone()
    };
    let helpdesk = Binding {
        id: Some(Uuid::from_u128(3)),
        kind: ChannelKind::Helpdesk,
        side: Side::Worker,
        external_id: "helpdesk.test#support".into(),
        settings: json!({"base_url": "https://helpdesk.example", "service_user": "bot@helpdesk.example"}),
        credential: None,
        ..tw.clone()
    };
    let other_job = worker_binding(4, tenant, Uuid::from_u128(201));
    let other_tenant = worker_binding(5, Uuid::from_u128(101), job);

    let store = Arc::new(BindingStore::default());
    store.replace_core(vec![
        tw.clone(),
        customer.clone(),
        helpdesk.clone(),
        other_job.clone(),
        other_tenant.clone(),
    ]);
    let worker = TelegramWorker::new(
        TelegramConfig {
            api_base: base.clone(),
        },
        store.clone(),
    )
    .unwrap();
    let mut reg = Registry::default();
    reg.register(Arc::new(worker));
    let mut st = EdgeState::new(reg, Arc::new(Unconfigured));
    st.bindings = store;
    st.core = Some(Arc::new(
        CoreLink::new("http://127.0.0.1:1", InternalKey::new(EDGE_KEY).unwrap()).unwrap(),
    ));
    let app = router(st);

    let post_note = |body: Value| {
        let req = common::json("POST", "/internal/worker-note", Some(EDGE_KEY), body);
        let app = app.clone();
        async move { send(&app, req).await }
    };

    // the Telegram worker binding with a telegram thread: posted into the topic (HTML, chunked by send_text)
    let (s, b) = post_note(note_body(tenant, job, tw_id, "telegram", "💬 hi <there>")).await;
    assert_eq!(s, StatusCode::NO_CONTENT, "{b}");
    let got = calls.lock().unwrap().clone();
    assert_eq!(got.len(), 1, "{got:?}");
    assert_eq!(got[0].0, "sendMessage");
    assert_eq!(got[0].1["chat_id"], json!(CHAT.parse::<i64>().unwrap()));
    assert_eq!(got[0].1["message_thread_id"], json!(77));
    assert_eq!(got[0].1["parse_mode"], json!("HTML"));
    let text = got[0].1["text"].as_str().unwrap();
    assert!(text.contains("💬 hi &lt;there&gt;"), "{text}");

    // the key gate comes first: no bearer, a wrong bearer
    let (s, b) = send(
        &app,
        common::json(
            "POST",
            "/internal/worker-note",
            None,
            note_body(tenant, job, tw_id, "telegram", "x"),
        ),
    )
    .await;
    assert_eq!(
        (s, common::conv::code(&b)),
        (StatusCode::UNAUTHORIZED, "unauthorized")
    );
    let (s, _) = send(
        &app,
        common::json(
            "POST",
            "/internal/worker-note",
            Some("nope"),
            note_body(tenant, job, tw_id, "telegram", "x"),
        ),
    )
    .await;
    assert_eq!(s, StatusCode::UNAUTHORIZED);

    // refusals: none of these posts anything (still one sendMessage in total)
    for (name, body) in [
        (
            "customer-side binding",
            note_body(tenant, job, customer.id.unwrap(), "telegram", "x"),
        ),
        (
            "thread of another kind",
            note_body(tenant, job, tw_id, "helpdesk", "x"),
        ),
        (
            "another job",
            note_body(tenant, job, other_job.id.unwrap(), "telegram", "x"),
        ),
        (
            "another tenant",
            note_body(tenant, job, other_tenant.id.unwrap(), "telegram", "x"),
        ),
        (
            "unknown binding",
            note_body(tenant, job, Uuid::from_u128(999), "telegram", "x"),
        ),
        // a helpdesk binding still needs the helpdesk worker connector: none is registered on this edge
        (
            "helpdesk binding without its connector",
            note_body(tenant, job, helpdesk.id.unwrap(), "helpdesk", "x"),
        ),
        (
            "helpdesk binding with a telegram thread",
            note_body(tenant, job, helpdesk.id.unwrap(), "telegram", "x"),
        ),
    ] {
        let (s, b) = post_note(body).await;
        assert_eq!(
            (s, common::conv::code(&b)),
            (StatusCode::NOT_FOUND, "channel_not_configured"),
            "{name}: {b}"
        );
    }
    assert_eq!(
        calls.lock().unwrap().len(),
        1,
        "no refused request reached Telegram"
    );
}

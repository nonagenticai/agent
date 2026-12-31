//! Operator replay of failed `conversation_export_outbox` rows (crate::routes::conversation_export): the outbox view
//! shows the last error and attempts before replay, an `operator` returns a failed row to pending with fresh
//! attempts (audited), and the sweeper claims it; other roles and non-failed rows are refused.
use crate::common;

use agent_api::conversation_export::sweep_once;
use axum::http::StatusCode;
use common::{TestEnv, get, insert_tenant, insert_user, json as json_req, person, send};
use serde_json::json;
use uuid::Uuid;

struct Fx {
    e: TestEnv,
    row: i64,
}

const LAST_ERROR: &str = "upsert: the conveyor refused the action (conveyor_action_refused)";

async fn setup() -> Fx {
    let e = common::env().await;
    let tenant = Uuid::new_v4();
    insert_tenant(&e.owner, tenant, "Alpha").await;
    insert_user(&e.owner, "u-op", tenant, "operator").await;
    insert_user(&e.owner, "u-agent", tenant, "support_agent").await;
    insert_user(&e.owner, "u-obs", tenant, "tenant_user").await;
    let job: Uuid = sqlx::query_scalar(
        "INSERT INTO jobs (tenant_id, key, label, pins, created_by) \
         VALUES ($1, 'j1', 'J1', '[]', 'test') RETURNING id",
    )
    .bind(tenant)
    .fetch_one(&e.owner)
    .await
    .unwrap();
    let row: i64 = sqlx::query_scalar(
        "INSERT INTO conversation_export_outbox \
             (tenant_id, job_id, conversation_id, message_id, seq, role, body, at_ms, state, attempts, last_error) \
         VALUES ($1, $2, 'conv-1', $3, 1, 'customer', 'hello', 0, 'failed', 8, $4) RETURNING id",
    )
    .bind(tenant)
    .bind(job)
    .bind(Uuid::now_v7())
    .bind(LAST_ERROR)
    .fetch_one(&e.owner)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO conversation_export_target (tenant_id, job_id, conveyor_tenant_id) VALUES ($1, $2, $3)",
    )
    .bind(tenant)
    .bind(job)
    .bind(Uuid::now_v7())
    .execute(&e.owner)
    .await
    .unwrap();
    Fx { e, row }
}

fn outbox_uri(suffix: &str) -> String {
    format!("/api/jobs/j1/conversation-export/outbox{suffix}")
}

#[tokio::test]
async fn outbox_view_shows_the_last_error_and_attempts_before_replay() {
    let fx = setup().await;
    let op = person("u-op", &[]);
    let (s, b) = send(&fx.e.app, get(&outbox_uri(""), Some(&op))).await;
    assert_eq!(s, StatusCode::OK, "{b}");
    let items = b["items"].as_array().unwrap();
    assert_eq!(items.len(), 1, "{b}");
    let row = &items[0];
    assert_eq!(row["id"], fx.row);
    assert_eq!(row["state"], "failed");
    assert_eq!(row["attempts"], 8);
    assert_eq!(row["last_error"], LAST_ERROR);
    assert!(
        row.get("body").is_none(),
        "the view never returns the message body: {row}"
    );
}

#[tokio::test]
async fn operator_replays_a_failed_row_and_the_sweeper_claims_it() {
    let fx = setup().await;
    let uri = outbox_uri(&format!("/{}/replay", fx.row));
    // not a staff operator: refused before anything changes
    for sub in ["u-agent", "u-obs"] {
        let (s, b) = send(
            &fx.e.app,
            json_req("POST", &uri, Some(&person(sub, &[])), json!({})),
        )
        .await;
        assert_eq!(s, StatusCode::FORBIDDEN, "{sub}: {b}");
        assert_eq!(b["error"]["missing_role"], "operator", "{sub}: {b}");
    }
    let op = person("u-op", &[]);
    let (s, b) = send(&fx.e.app, json_req("POST", &uri, Some(&op), json!({}))).await;
    assert_eq!(s, StatusCode::OK, "{b}");
    assert_eq!(b["state"], "pending", "{b}");
    assert_eq!(b["attempts"], 0, "fresh attempts: {b}");
    assert_eq!(
        b["last_error"], LAST_ERROR,
        "history kept until the sweep: {b}"
    );
    assert!(b["sent_at"].is_null(), "{b}");
    let audited: Vec<(String, Option<String>)> = sqlx::query_as(
        "SELECT action, job FROM audit_event WHERE resource_id = $1 AND action = 'conversation_export.replay'",
    )
    .bind(fx.row.to_string())
    .fetch_all(&fx.e.owner)
    .await
    .unwrap();
    assert_eq!(
        audited,
        vec![(
            "conversation_export.replay".to_string(),
            Some("j1".to_string())
        )],
        "the replay is audited in the tenant log"
    );
    // the next sweep claims the row (attempts 0 -> 1); with no conveyor configured it retries pending
    let processed = sweep_once(&fx.e.state).await.unwrap();
    assert_eq!(processed, 1, "the replayed row was claimed by the sweeper");
    let (state, attempts): (String, i32) =
        sqlx::query_as("SELECT state, attempts FROM conversation_export_outbox WHERE id = $1")
            .bind(fx.row)
            .fetch_one(&fx.e.owner)
            .await
            .unwrap();
    assert_eq!(attempts, 1, "fresh attempt counted by the claim");
    assert_eq!(
        state, "pending",
        "a failed export retries while under MAX_ATTEMPTS"
    );
}

#[tokio::test]
async fn replay_refuses_non_failed_and_unknown_rows() {
    let fx = setup().await;
    let op = person("u-op", &[]);
    sqlx::query(
        "UPDATE conversation_export_outbox SET state = 'pending', attempts = 1 WHERE id = $1",
    )
    .bind(fx.row)
    .execute(&fx.e.owner)
    .await
    .unwrap();
    let uri = outbox_uri(&format!("/{}/replay", fx.row));
    let (s, b) = send(&fx.e.app, json_req("POST", &uri, Some(&op), json!({}))).await;
    assert_eq!(s, StatusCode::CONFLICT, "{b}");
    assert_eq!(b["error"]["code"], "not_replayable", "{b}");
    let (s, b) = send(
        &fx.e.app,
        json_req("POST", &outbox_uri("/999999/replay"), Some(&op), json!({})),
    )
    .await;
    assert_eq!(s, StatusCode::NOT_FOUND, "{b}");
    assert_eq!(b["error"]["code"], "export_row_not_found", "{b}");
    let (s, b) = send(
        &fx.e.app,
        json_req("POST", &outbox_uri("/abc/replay"), Some(&op), json!({})),
    )
    .await;
    assert_eq!(s, StatusCode::NOT_FOUND, "{b}");
    assert_eq!(b["error"]["code"], "export_row_not_found", "{b}");
}

/// One POST the fake conveyor saw: the action name, the Authorization and Idempotency-Key headers, the body.
type Seen = std::sync::Arc<
    std::sync::Mutex<Vec<(String, Option<String>, Option<String>, serde_json::Value)>>,
>;

/// A fake conveyor: every `POST /api/actions/{action}/invocations` is recorded and answers `{"output": {}}`.
async fn fake_conveyor() -> (String, Seen) {
    use axum::extract::{Path, State};
    use axum::http::HeaderMap;
    let seen: Seen = std::sync::Arc::default();
    let app = axum::Router::new()
        .route(
            "/api/actions/{action}/invocations",
            axum::routing::post(
                |State(seen): State<Seen>,
                 Path(action): Path<String>,
                 headers: HeaderMap,
                 axum::Json(body): axum::Json<serde_json::Value>| async move {
                    let hdr = |name: &str| {
                        headers
                            .get(name)
                            .and_then(|v| v.to_str().ok())
                            .map(str::to_string)
                    };
                    seen.lock().unwrap().push((
                        action,
                        hdr("authorization"),
                        hdr("idempotency-key"),
                        body,
                    ));
                    axum::Json(serde_json::json!({"output": {}}))
                },
            ),
        )
        .with_state(seen.clone());
    let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = l.local_addr().unwrap();
    tokio::spawn(async move {
        axum::serve(l, app).await.unwrap();
    });
    (format!("http://{addr}"), seen)
}

/// @verify=WSA-EXPORT.1: the conversation transcript exports to the site's own Conveyor tenant
/// WSA-EXPORT.1: a web-chat conversation of a job mapped in `conversation_export_target` is exported to that
/// site's own Conveyor tenant with the session's origin, landing page, referrer and UTM values in the
/// conversation meta, authenticated with the target tenant's own minted Conveyor bearer; the outbox row ends
/// `sent`.
#[tokio::test]
async fn a_web_chat_conversation_exports_to_its_own_conveyor_tenant_with_attribution() {
    use crate::common::conv;
    use axum::http::StatusCode;

    let (url, seen) = fake_conveyor().await;
    let target = Uuid::new_v4();
    let other = Uuid::new_v4();
    common::minter::grant_shared(target, "conveyor", "conv-token-this-site");
    common::minter::grant_shared(other, "conveyor", "conv-token-other-site");
    let c = conv::setup_with(|v| {
        v.insert("CONVEYOR_URL".into(), url.clone());
    })
    .await;
    sqlx::query(
        "INSERT INTO conversation_export_target (tenant_id, job_id, conveyor_tenant_id) VALUES ($1, $2, $3)",
    )
    .bind(c.t)
    .bind(c.job)
    .bind(target)
    .execute(&c.e.owner)
    .await
    .unwrap();

    // the widget opens a session with page_url and referrer on the allowed origin; the first message ties it
    // to its conversation
    let ip = hex::encode(<sha2::Sha256 as sha2::Digest>::digest(b"wsa-export"));
    let (s, b) = c
        .internal(
            "/api/internal/channel/webchat/sessions",
            json!({
                "binding_id": c.wc, "widget_key": "wk_test", "origin": "https://chat.nonagentic.ai",
                "ip_hash": ip,
                "page_url": "https://chat.nonagentic.ai/pricing?utm_source=newsletter&utm_medium=email&utm_campaign=launch&utm_term=pro&utm_content=hero",
                "referrer": "https://search.example/path?q=agent#frag",
            }),
        )
        .await;
    assert_eq!(s, StatusCode::CREATED, "{b}");
    let sid = Uuid::parse_str(b["session_id"].as_str().expect("session_id")).unwrap();
    let (conv_id, _case) = c
        .customer_case(
            "wc-export",
            "m-export-1",
            "Hello, I have a question about pricing.",
        )
        .await;
    sqlx::query("UPDATE web_chat_session SET conversation_id = $2 WHERE id = $1")
        .bind(sid)
        .bind(&conv_id)
        .execute(&c.e.owner)
        .await
        .unwrap();

    let processed = agent_api::conversation_export::sweep_once(&c.e.state)
        .await
        .unwrap();
    assert_eq!(processed, 1, "the one customer message was exported");

    let calls = seen.lock().unwrap().clone();
    assert_eq!(calls.len(), 2, "upsert then import_turns: {calls:?}");
    let (action, auth, idem, body) = &calls[0];
    assert_eq!(action, "conversations.upsert");
    assert_eq!(
        auth.as_deref(),
        Some("Bearer conv-token-this-site"),
        "the mapped site's own Conveyor bearer, never another tenant's"
    );
    assert!(idem.is_some(), "the upsert carries an idempotency key");
    assert_eq!(body["input"]["external_id"], conv_id.as_str());
    assert_eq!(body["input"]["channel"], "web_chat");
    let meta = &body["input"]["meta"];
    assert_eq!(meta["source"], "agent");
    assert_eq!(meta["origin"], "https://chat.nonagentic.ai");
    assert_eq!(meta["landing_url"], "https://chat.nonagentic.ai/pricing");
    assert_eq!(meta["referrer_url"], "https://search.example/path");
    assert_eq!(meta["utm_source"], "newsletter");
    assert_eq!(meta["utm_medium"], "email");
    assert_eq!(meta["utm_campaign"], "launch");
    assert_eq!(meta["utm_term"], "pro");
    assert_eq!(meta["utm_content"], "hero");

    let (action, auth, _, body) = &calls[1];
    assert_eq!(action, "conversations.import_turns");
    assert_eq!(auth.as_deref(), Some("Bearer conv-token-this-site"));
    assert_eq!(body["input"]["external_id"], conv_id.as_str());
    let turns = body["input"]["turns"].as_array().expect("turns");
    assert_eq!(turns.len(), 1);
    assert_eq!(turns[0]["role"], "user");
    assert_eq!(turns[0]["body"], "Hello, I have a question about pricing.");

    let state: String = sqlx::query_scalar(
        "SELECT state FROM conversation_export_outbox WHERE conversation_id = $1",
    )
    .bind(&conv_id)
    .fetch_one(&c.e.owner)
    .await
    .unwrap();
    assert_eq!(state, "sent");
}

//! Minimal platform ERP module (0297): install, management API, tenant/env isolation and the in-process runtime
//! operations with the `platform_erp@1` template's field maps.
use crate::common;

use agent_api::connectors::resolve::{
    OperationRoute, RouteData, RouteInstance, RouteTarget, route_readiness,
};
use agent_api::connectors::runtime::{ConnectorExecutor, Env, OpRequest, OpState, ResolvedTarget};
use agent_api::connectors::wire::OpError;
use common::{TestEnv, get, insert_tenant, insert_user, json as req, person, send};
use serde_json::{Map, Value, json};
use uuid::Uuid;

const TEMPLATE: &str = include_str!("../seed/connectors/platform_erp/template.json");

async fn publish_erp_template(e: &TestEnv) {
    let body: Value = serde_json::from_str(TEMPLATE).expect("seed template JSON");
    let (s, b) = send(
        &e.app,
        req(
            "POST",
            "/api/platform/connector-templates",
            Some(&common::super_admin()),
            body,
        ),
    )
    .await;
    assert_eq!(s, axum::http::StatusCode::CREATED, "create template: {b}");
    let (s, b) = send(
        &e.app,
        req(
            "POST",
            "/api/platform/connector-templates/platform_erp/1/publish",
            Some(&common::super_admin()),
            json!({}),
        ),
    )
    .await;
    assert_eq!(s, axum::http::StatusCode::OK, "publish template: {b}");
    assert_eq!(b["status"], "active");
    assert_eq!(b["platform_connector"], true);
    assert_eq!(b["transport"], "platform");
    assert_eq!(b["auth_kind"], "none");
    assert_eq!(b["credential_schema"], json!([]));
}

struct World {
    e: TestEnv,
    a: Uuid,
    b: Uuid,
    im_a: String,
    im_b: String,
    member_a: String,
    member_b: String,
}

async fn world() -> World {
    let e = common::env().await;
    publish_erp_template(&e).await;
    let a = Uuid::new_v4();
    let b = Uuid::new_v4();
    insert_tenant(&e.owner, a, "ERP Tenant A").await;
    insert_tenant(&e.owner, b, "ERP Tenant B").await;
    insert_user(&e.owner, "erp-im-a", a, "integrations_manager").await;
    insert_user(&e.owner, "erp-im-b", b, "integrations_manager").await;
    insert_user(&e.owner, "erp-member-a", a, "tenant_user").await;
    insert_user(&e.owner, "erp-member-b", b, "tenant_user").await;
    World {
        e,
        a,
        b,
        im_a: person("erp-im-a", &[]),
        im_b: person("erp-im-b", &[]),
        member_a: person("erp-member-a", &[]),
        member_b: person("erp-member-b", &[]),
    }
}

async fn install(w: &World, token: &str) -> (axum::http::StatusCode, Value) {
    send(
        &w.e.app,
        req("POST", "/api/erp/install", Some(token), json!({})),
    )
    .await
}

async fn put_entry_ok(
    e: &TestEnv,
    token: &str,
    col: &str,
    id: &str,
    env: &str,
    body: Value,
) -> Value {
    let uri = if env == "prod" {
        format!("/api/erp/{col}/{id}")
    } else {
        format!("/api/erp/{col}/{id}?env={env}")
    };
    let (s, b) = send(&e.app, req("PUT", &uri, Some(token), body)).await;
    assert_eq!(s, axum::http::StatusCode::OK, "PUT {uri}: {b}");
    b
}

/// Seed the Demo Retail-shaped rows through the tenant management API.
async fn seed_retail(e: &TestEnv, token: &str, env: &str, slug: &str) {
    let email = format!("emma.{slug}@example.test");
    put_entry_ok(
        e,
        token,
        "parties",
        "C-20001",
        env,
        json!({
            "name": format!("Emma {slug}"), "email": email, "phone": "+44 20 7946 0958",
            "postal_address": {"line1": "14 Brook Street", "postcode": "W1K 4HR", "city": "London", "country": "GB"},
            "locale": "en", "roles": ["customer"]
        }),
    )
    .await;
    put_entry_ok(
        e,
        token,
        "offerings",
        "OFF-RUG-160",
        env,
        json!({
            "sku": "OFF-RUG-160", "name": "Wool rug 160x230", "description": "Hand-woven wool rug",
            "category": "home", "brand": "Demo Home", "price": {"amount": "340.00", "currency": "EUR"},
            "availability": "in_stock", "stock_level": 6, "warranty_months": 24
        }),
    )
    .await;
    put_entry_ok(
        e,
        token,
        "orders",
        "RET-01",
        env,
        json!({
            "party_id": "C-20001", "status": "delivered", "placed_at": "2026-10-02T09:14:00Z",
            "delivered_at": "2026-10-07T13:40:00Z",
            "lines": [
                {"name": "Linen throw", "offering_id": "OFF-LIN-THROW", "quantity": 1,
                 "unit_price": {"amount": "89.00", "currency": "EUR"}},
                {"name": "Wool rug 160x230", "offering_id": "OFF-RUG-160", "quantity": 1,
                 "unit_price": {"amount": "340.00", "currency": "EUR"}}
            ],
            "total": {"amount": "429.00", "currency": "EUR"}, "delivery_type": "delivery",
            "payment_method_ref": "Visa", "email": email, "postcode": "W1K 4HR"
        }),
    )
    .await;
    put_entry_ok(
        e,
        token,
        "orders",
        "RET-02",
        env,
        json!({
            "party_id": "C-20001", "status": "in_transit", "placed_at": "2026-10-16T18:02:00Z",
            "lines": [{"name": "Stoneware mug set (4)", "offering_id": "OFF-MUG-SET4", "quantity": 1,
                       "unit_price": {"amount": "38.00", "currency": "EUR"}}],
            "total": {"amount": "38.00", "currency": "EUR"}, "delivery_type": "delivery",
            "payment_method_ref": "Visa", "email": email, "postcode": "W1K 4HR"
        }),
    )
    .await;
    put_entry_ok(
        e,
        token,
        "orders",
        "RET-04",
        env,
        json!({
            "party_id": "C-20001", "status": "processing", "placed_at": "2026-10-19T15:30:00Z",
            "lines": [{"name": "Linen bedding set", "offering_id": "OFF-LIN-BED", "quantity": 1,
                       "unit_price": {"amount": "149.00", "currency": "EUR"}}],
            "total": {"amount": "149.00", "currency": "EUR"}, "delivery_type": "pickup",
            "payment_method_ref": "PayPal", "email": email, "postcode": "W1K 4HR"
        }),
    )
    .await;
    put_entry_ok(
        e,
        token,
        "deliveries",
        "SHP-LATE-01",
        env,
        json!({
            "order_id": "RET-02", "status": "delayed", "carrier": "PostNL",
            "tracking_ref": "3SDEMOLATE01", "tracking_url": "https://track.example.test/3SDEMOLATE01",
            "expected_window": "2026-10-20T17:00:00Z",
            "address": "14 Brook Street, W1K 4HR London",
            "events": [
                {"at": "2026-10-17T08:10:00Z", "description": "Parcel received by carrier", "location": "Utrecht"},
                {"at": "2026-10-18T06:40:00Z", "description": "Delayed at sorting centre", "location": "Nieuwegein"}
            ]
        }),
    )
    .await;
    put_entry_ok(
        e,
        token,
        "deliveries",
        "SHP-DEL-01",
        env,
        json!({
            "order_id": "RET-01", "status": "delivered", "carrier": "DHL",
            "tracking_ref": "DELIVERED01", "expected_window": "2026-10-07T13:00:00Z",
            "address": "14 Brook Street, W1K 4HR London",
            "delivered_at": "2026-10-07T13:40:00Z", "events": []
        }),
    )
    .await;
    put_entry_ok(
        e,
        token,
        "payments",
        "PAY-1001",
        env,
        json!({
            "order_id": "RET-01", "party_id": "C-20001", "direction": "charge",
            "amount": {"amount": "429.00", "currency": "EUR"}, "method_ref": "Visa",
            "status": "captured", "date": "2026-10-02T09:14:40Z", "email": email, "postcode": "W1K 4HR"
        }),
    )
    .await;
    put_entry_ok(
        e,
        token,
        "payments",
        "PAY-1002",
        env,
        json!({
            "order_id": "RET-02", "party_id": "C-20001", "direction": "charge",
            "amount": {"amount": "38.00", "currency": "EUR"}, "method_ref": "Visa",
            "status": "captured", "date": "2026-10-16T18:02:40Z", "email": email, "postcode": "W1K 4HR"
        }),
    )
    .await;
    put_entry_ok(
        e,
        token,
        "payments",
        "PAY-PEND-01",
        env,
        json!({
            "order_id": "RET-04", "party_id": "C-20001", "direction": "charge",
            "amount": {"amount": "149.00", "currency": "EUR"}, "method_ref": "PayPal",
            "status": "pending", "date": "2026-10-19T15:31:00Z", "email": email, "postcode": "W1K 4HR"
        }),
    )
    .await;
    put_entry_ok(
        e,
        token,
        "contracts",
        "CON-1001",
        env,
        json!({
            "order_id": "RET-01", "party_id": "C-20001", "contract_type": "terms",
            "status": "accepted", "terms_version": "v2", "accepted_at": "2026-10-02T09:15:00Z",
            "url": "https://example.test/terms/v2"
        }),
    )
    .await;
    put_entry_ok(
        e,
        token,
        "documents",
        "DOC-INV-1001",
        env,
        json!({
            "order_id": "RET-01", "party_id": "C-20001", "kind": "invoice",
            "issue_date": "2026-10-02", "url": "https://example.test/invoices/RET-01.pdf"
        }),
    )
    .await;
}

fn m(v: Value) -> Map<String, Value> {
    v.as_object().cloned().expect("JSON object")
}

async fn exec(
    db: &sqlx::PgPool,
    tenant: Uuid,
    env: &str,
    op: &str,
    inputs: Value,
) -> Result<Value, OpError> {
    agent_api::erp::execute(db, tenant, env, op, &m(inputs))
        .await
        .map(|r| r.body)
}

async fn audit_count(e: &TestEnv, action: &str) -> i64 {
    sqlx::query_scalar("SELECT count(*) FROM audit_event WHERE action = $1")
        .bind(action)
        .fetch_one(&e.owner)
        .await
        .unwrap()
}

#[tokio::test]
async fn install_is_idempotent_and_provisions_the_platform_instance() {
    let w = world().await;
    // member (observer) cannot install (integrations_manager only)
    let (s, b) = install(&w, &w.member_a).await;
    assert_eq!(s, axum::http::StatusCode::FORBIDDEN, "{b}");
    assert_eq!(b["error"]["missing_role"], "integrations_manager");

    let (s, b) = install(&w, &w.im_a).await;
    assert_eq!(s, axum::http::StatusCode::OK, "{b}");
    assert_eq!(b["id"], "platform-erp");
    assert_eq!(b["template_key"], "platform_erp");
    assert_eq!(b["template_version"], "1");
    assert_eq!(b["template_scope"], "platform");
    assert_eq!(b["env"], "all");
    assert_eq!(b["platform"], true);
    assert_eq!(b["stub"], false);
    assert_eq!(b["status"], "ok");
    assert_eq!(b["credential_required"], false);
    assert_eq!(audit_count(&w.e, "erp.install").await, 1);

    // idempotent: a second call returns the same instance and records no duplicate audit row
    let (s, b2) = install(&w, &w.im_a).await;
    assert_eq!(s, axum::http::StatusCode::OK, "{b2}");
    assert_eq!(b2["id"], "platform-erp");
    assert_eq!(audit_count(&w.e, "erp.install").await, 1);
    let n: i64 =
        sqlx::query_scalar("SELECT count(*) FROM connector_instance WHERE id = 'platform-erp'")
            .fetch_one(&w.e.owner)
            .await
            .unwrap();
    assert_eq!(n, 1);

    // the member reads it through the ordinary systems API; platform connectors are contract-exempt
    let (s, b) = send(
        &w.e.app,
        get("/api/connections/systems/platform-erp", Some(&w.member_a)),
    )
    .await;
    assert_eq!(s, axum::http::StatusCode::OK, "{b}");
    assert_eq!(b["instance"]["platform"], true);
    assert_eq!(b["instance"]["env"], "all");
    assert_eq!(b["instance"]["status"], "ok");
    assert_eq!(b["instance"]["template_key"], "platform_erp");
    let (s, b) = send(
        &w.e.app,
        req(
            "POST",
            "/api/connections/systems/platform-erp/contract-tests",
            Some(&w.im_a),
            json!({"op": "order.read"}),
        ),
    )
    .await;
    assert_eq!(s, axum::http::StatusCode::OK, "{b}");
    assert_eq!(b["outcome"], "not_run");
    assert_eq!(b["code"], "not_applicable");

    // route readiness treats a platform instance as ready without a tenant contract test
    let data = RouteData {
        instances: vec![RouteInstance {
            id: "platform-erp".into(),
            label: "Platform ERP".into(),
            env: "all".into(),
            stub: false,
            platform: true,
            template_key: "platform_erp".into(),
            template_version: "1".into(),
            status: "ok".into(),
        }],
        routes: vec![OperationRoute {
            object: "order".into(),
            verb: "read".into(),
            variant: "*".into(),
            env: "prod".into(),
            target: RouteTarget::Instance {
                instance_id: "platform-erp".into(),
                detail: None,
            },
            updated_by: "test".into(),
            updated_at: "".into(),
        }],
        ..RouteData::default()
    };
    let (route, inherited, readiness) = route_readiness(
        &data,
        &agent_api::connectors::model::OpRef {
            object: "order".into(),
            verb: "read".into(),
            variant: "*".into(),
        },
        "prod",
    );
    assert!(route.is_some() && !inherited);
    assert_eq!(readiness, "ok");
}

#[tokio::test]
async fn management_api_is_tenant_and_env_scoped_and_audits_ids_only() {
    let w = world().await;
    // member writes are forbidden
    let (s, b) = send(
        &w.e.app,
        req(
            "PUT",
            "/api/erp/parties/P-1",
            Some(&w.member_a),
            json!({"name": "Nope"}),
        ),
    )
    .await;
    assert_eq!(s, axum::http::StatusCode::FORBIDDEN, "{b}");
    assert_eq!(b["error"]["missing_role"], "integrations_manager");
    let (s, b) = send(
        &w.e.app,
        req(
            "DELETE",
            "/api/erp/parties/P-1",
            Some(&w.member_a),
            json!(null),
        ),
    )
    .await;
    assert_eq!(s, axum::http::StatusCode::FORBIDDEN, "{b}");

    let a_prod = put_entry_ok(
        &w.e,
        &w.im_a,
        "parties",
        "P-1",
        "prod",
        json!({"name": "Ada Prod", "email": "ada.prod@example.test", "roles": ["customer"], "tier": "gold"}),
    )
    .await;
    assert_eq!(a_prod["party_id"], "P-1");
    assert_eq!(a_prod["name"], "Ada Prod");
    assert_eq!(a_prod["tier"], "gold");
    put_entry_ok(
        &w.e,
        &w.im_a,
        "parties",
        "P-1",
        "test",
        json!({"name": "Ada Test", "email": "ada.test@example.test"}),
    )
    .await;
    put_entry_ok(
        &w.e,
        &w.im_b,
        "parties",
        "P-1",
        "prod",
        json!({"name": "Bob Prod", "email": "bob.prod@example.test"}),
    )
    .await;

    // member lists/reads: tenant A prod by default, test with env=test
    let (s, b) = send(&w.e.app, get("/api/erp/parties", Some(&w.member_a))).await;
    assert_eq!(s, axum::http::StatusCode::OK, "{b}");
    assert_eq!(b["items"].as_array().unwrap().len(), 1);
    assert_eq!(b["items"][0]["name"], "Ada Prod");
    let (s, b) = send(
        &w.e.app,
        get("/api/erp/parties?env=test", Some(&w.member_a)),
    )
    .await;
    assert_eq!(s, axum::http::StatusCode::OK, "{b}");
    assert_eq!(b["items"][0]["name"], "Ada Test");
    let (s, b) = send(&w.e.app, get("/api/erp/parties", Some(&w.member_b))).await;
    assert_eq!(s, axum::http::StatusCode::OK, "{b}");
    assert_eq!(b["items"][0]["name"], "Bob Prod");
    let (s, b) = send(&w.e.app, get("/api/erp/parties/P-1", Some(&w.member_a))).await;
    assert_eq!(s, axum::http::StatusCode::OK, "{b}");
    assert_eq!(b["name"], "Ada Prod");
    let (s, b) = send(&w.e.app, get("/api/erp/parties/missing", Some(&w.member_a))).await;
    assert_eq!(s, axum::http::StatusCode::NOT_FOUND, "{b}");
    assert_eq!(b["error"]["code"], "not_found");

    // validation refusals
    let (s, b) = send(
        &w.e.app,
        req(
            "PUT",
            "/api/erp/parties/P-1?env=staging",
            Some(&w.im_a),
            json!({"name": "x"}),
        ),
    )
    .await;
    assert_eq!(
        (s, b["error"]["code"].as_str()),
        (
            axum::http::StatusCode::UNPROCESSABLE_ENTITY,
            Some("invalid_input")
        )
    );
    let (s, b) = send(
        &w.e.app,
        req(
            "PUT",
            "/api/erp/parties/P-1",
            Some(&w.im_a),
            json!({"party_id": "OTHER", "name": "x"}),
        ),
    )
    .await;
    assert_eq!(
        (s, b["error"]["code"].as_str()),
        (
            axum::http::StatusCode::UNPROCESSABLE_ENTITY,
            Some("invalid_input")
        )
    );
    let (s, b) = send(&w.e.app, get("/api/erp/unknown", Some(&w.member_a))).await;
    assert_eq!(
        (s, b["error"]["code"].as_str()),
        (axum::http::StatusCode::NOT_FOUND, Some("not_found"))
    );

    // audit rows carry ids/counts only — never the party's email or name
    let details: Vec<String> = sqlx::query_scalar(
        "SELECT details::text FROM audit_event WHERE action = 'erp.entry.upsert' ORDER BY id",
    )
    .fetch_all(&w.e.owner)
    .await
    .unwrap();
    assert!(!details.is_empty());
    for d in &details {
        assert!(
            !d.contains("ada.prod@example.test"),
            "audit leaked email: {d}"
        );
        assert!(!d.contains("Ada Prod"), "audit leaked name: {d}");
        assert!(!d.contains("@"), "audit leaked a person-shaped value: {d}");
        assert!(d.contains("collection") && d.contains("env"), "{d}");
    }

    // delete is env-scoped: deleting prod leaves the test row
    let (s, b) = send(
        &w.e.app,
        req("DELETE", "/api/erp/parties/P-1", Some(&w.im_a), json!(null)),
    )
    .await;
    assert_eq!(s, axum::http::StatusCode::NO_CONTENT, "{b}");
    let (s, _) = send(&w.e.app, get("/api/erp/parties/P-1", Some(&w.member_a))).await;
    assert_eq!(s, axum::http::StatusCode::NOT_FOUND);
    let (s, b) = send(
        &w.e.app,
        get("/api/erp/parties/P-1?env=test", Some(&w.member_a)),
    )
    .await;
    assert_eq!(s, axum::http::StatusCode::OK, "{b}");
    let (s, b) = send(
        &w.e.app,
        req("DELETE", "/api/erp/parties/P-1", Some(&w.im_a), json!(null)),
    )
    .await;
    assert_eq!(
        (s, b["error"]["code"].as_str()),
        (axum::http::StatusCode::NOT_FOUND, Some("not_found"))
    );
    assert_eq!(audit_count(&w.e, "erp.entry.delete").await, 1);
    assert_eq!(audit_count(&w.e, "erp.entry.upsert").await, 3);

    // RLS: agent_runtime sees nothing without a tenant scope and only the scoped tenant's rows
    let rt = common::runtime_pool(&w.e.owner).await;
    let mut tx = rt.begin().await.unwrap();
    let unscoped: i64 = sqlx::query_scalar("SELECT count(*) FROM erp_party")
        .fetch_one(&mut *tx)
        .await
        .unwrap();
    assert_eq!(unscoped, 0, "RLS hides rows without a tenant GUC");
    tx.rollback().await.unwrap();
    let mut tx = rt.begin().await.unwrap();
    sqlx::query("SELECT set_config('app.current_tenant', $1, true)")
        .bind(w.a.to_string())
        .execute(&mut *tx)
        .await
        .unwrap();
    let scoped_ids: Vec<String> = sqlx::query_scalar("SELECT id FROM erp_party ORDER BY id")
        .fetch_all(&mut *tx)
        .await
        .unwrap();
    assert_eq!(scoped_ids, vec!["P-1".to_string()]);
    let scoped_envs: Vec<String> = sqlx::query_scalar("SELECT env FROM erp_party ORDER BY env")
        .fetch_all(&mut *tx)
        .await
        .unwrap();
    assert_eq!(scoped_envs, vec!["test".to_string()]);
    tx.rollback().await.unwrap();
}

#[tokio::test]
async fn operations_are_scoped_and_validate_state() {
    let w = world().await;
    let (s, b) = install(&w, &w.im_a).await;
    assert_eq!(s, axum::http::StatusCode::OK, "{b}");
    seed_retail(&w.e, &w.im_a, "prod", "a").await;
    seed_retail(&w.e, &w.im_b, "prod", "b").await;
    seed_retail(&w.e, &w.im_a, "test", "t").await;
    // change the test-env RET-04 so the env partition is observable
    put_entry_ok(
        &w.e,
        &w.im_a,
        "orders",
        "RET-04",
        "test",
        json!({
            "party_id": "C-20001", "status": "cancelled", "placed_at": "2026-10-19T15:30:00Z",
            "lines": [], "total": {"amount": "149.00", "currency": "EUR"},
            "delivery_type": "pickup", "payment_method_ref": "PayPal",
            "email": "emma.t@example.test", "postcode": "W1K 4HR"
        }),
    )
    .await;
    let db = &w.e.state.db;

    // order.list / order.read are scoped by tenant and env
    let prod = exec(
        db,
        w.a,
        "prod",
        "order.list",
        json!({"party_id": "C-20001"}),
    )
    .await
    .unwrap();
    assert_eq!(prod["orders"].as_array().unwrap().len(), 3);
    let test = exec(
        db,
        w.a,
        "test",
        "order.list",
        json!({"party_id": "C-20001"}),
    )
    .await
    .unwrap();
    assert_eq!(test["orders"].as_array().unwrap().len(), 3);
    let read_a = exec(db, w.a, "prod", "order.read", json!({"order_id": "RET-01"}))
        .await
        .unwrap();
    assert_eq!(read_a["status"], "delivered");
    assert_eq!(read_a["party_id"], "C-20001");
    assert_eq!(read_a["email"], "emma.a@example.test");
    assert_eq!(read_a["postcode"], "W1K 4HR");
    assert_eq!(read_a["placed_at"], "2026-10-02T09:14:00Z");
    assert_eq!(read_a["delivered_at"], "2026-10-07T13:40:00Z");
    assert_eq!(read_a["lines"].as_array().unwrap().len(), 2);
    let read_b = exec(db, w.b, "prod", "order.read", json!({"order_id": "RET-01"}))
        .await
        .unwrap();
    assert_eq!(read_b["email"], "emma.b@example.test");
    assert_eq!(
        exec(db, w.a, "prod", "order.read", json!({"order_id": "RET-04"}))
            .await
            .unwrap()["status"],
        "processing"
    );
    assert_eq!(
        exec(db, w.a, "test", "order.read", json!({"order_id": "RET-04"}))
            .await
            .unwrap()["status"],
        "cancelled"
    );
    assert_eq!(
        exec(db, w.a, "prod", "order.read", json!({"order_id": "NOPE"}))
            .await
            .unwrap_err()
            .code,
        "not_found"
    );
    assert_eq!(
        exec(db, w.a, "prod", "order.read", json!({}))
            .await
            .unwrap_err()
            .code,
        "invalid_input"
    );

    // order.cancel: valid state -> cancelled + refund_expected; delivered -> invalid_state; then read agrees
    let cancelled = exec(
        db,
        w.a,
        "prod",
        "order.cancel",
        json!({"order_id": "RET-02", "reason": "changed my mind"}),
    )
    .await
    .unwrap();
    assert_eq!(cancelled["status"], "cancelled");
    assert_eq!(cancelled["refund_expected"], true);
    assert_eq!(
        exec(db, w.a, "prod", "order.read", json!({"order_id": "RET-02"}))
            .await
            .unwrap()["status"],
        "cancelled"
    );
    assert_eq!(
        exec(
            db,
            w.a,
            "prod",
            "order.cancel",
            json!({"order_id": "RET-01", "reason": "late"})
        )
        .await
        .unwrap_err()
        .code,
        "invalid_state"
    );
    assert_eq!(
        exec(db, w.a, "prod", "order.cancel", json!({"order_id": "NOPE"}))
            .await
            .unwrap_err()
            .code,
        "not_found"
    );

    // order.modify recomputes the total from lines and refuses a non-array
    let modified = exec(
        db,
        w.a,
        "prod",
        "order.modify",
        json!({"order_id": "RET-04", "lines": [
            {"name": "Linen bedding set", "quantity": 2, "unit_price": {"amount": "10.50", "currency": "EUR"}}
        ]}),
    )
    .await
    .unwrap();
    assert_eq!(
        modified["total"],
        json!({"amount": "21.00", "currency": "EUR"})
    );
    assert_eq!(modified["lines"].as_array().unwrap().len(), 1);
    assert_eq!(
        exec(
            db,
            w.a,
            "prod",
            "order.modify",
            json!({"order_id": "RET-04", "lines": "nope"})
        )
        .await
        .unwrap_err()
        .code,
        "invalid_input"
    );

    // delivery.read / by tracking ref / redirect / report_problem
    let delivery = exec(
        db,
        w.a,
        "prod",
        "delivery.read",
        json!({"order_id": "RET-02"}),
    )
    .await
    .unwrap();
    let item = &delivery["items"][0];
    assert_eq!(item["status"], "delayed");
    assert_eq!(item["tracking"], "3SDEMOLATE01");
    assert_eq!(item["carrier"], "PostNL");
    assert_eq!(item["eta"], "2026-10-20T17:00:00Z");
    assert_eq!(delivery["items"].as_array().unwrap().len(), 1);
    let by_ref = exec(
        db,
        w.a,
        "prod",
        "delivery.read{by_tracking_ref}",
        json!({"tracking_ref": "3SDEMOLATE01"}),
    )
    .await
    .unwrap();
    assert_eq!(by_ref["items"][0]["status"], "delayed");
    let redirected = exec(
        db,
        w.a,
        "prod",
        "delivery.redirect",
        json!({"delivery_id": "SHP-LATE-01", "address": "2 New Street, London"}),
    )
    .await
    .unwrap();
    assert_eq!(redirected["address"], "2 New Street, London");
    assert_eq!(
        exec(
            db,
            w.a,
            "prod",
            "delivery.redirect",
            json!({"delivery_id": "SHP-DEL-01", "address": "x"})
        )
        .await
        .unwrap_err()
        .code,
        "invalid_state"
    );
    let problem = exec(
        db,
        w.a,
        "prod",
        "delivery.report_problem",
        json!({"delivery_id": "SHP-LATE-01", "problem": "Parcel is two days late", "photo_ref": "ph-1"}),
    )
    .await
    .unwrap();
    assert!(problem["id"].as_str().unwrap().starts_with("PRB-"));
    assert_eq!(problem["status"], "reported");
    let problem2 = exec(
        db,
        w.a,
        "prod",
        "delivery.report_problem",
        json!({"order_id": "RET-02", "problem": "Still late"}),
    )
    .await
    .unwrap();
    assert_ne!(problem["id"], problem2["id"]);
    assert!(problem2["id"].as_str().unwrap().starts_with("PRB-"));

    // offerings, parties
    let list = exec(db, w.a, "prod", "offering.list", json!({"query": "rug"}))
        .await
        .unwrap();
    assert_eq!(list["offerings"].as_array().unwrap().len(), 1);
    assert_eq!(list["offerings"][0]["offering_id"], "OFF-RUG-160");
    let empty = exec(
        db,
        w.a,
        "prod",
        "offering.list",
        json!({"query": "rug", "category": "garden"}),
    )
    .await
    .unwrap();
    assert!(empty["offerings"].as_array().unwrap().is_empty());
    let offering = exec(
        db,
        w.a,
        "prod",
        "offering.read",
        json!({"offering_id": "OFF-RUG-160"}),
    )
    .await
    .unwrap();
    assert_eq!(offering["sku"], "OFF-RUG-160");
    assert_eq!(offering["stock_level"], 6);
    let parties = exec(
        db,
        w.a,
        "prod",
        "party.list",
        json!({"email": "EMMA.A@example.test"}),
    )
    .await
    .unwrap();
    assert_eq!(parties["customers"].as_array().unwrap().len(), 1);
    assert_eq!(parties["customers"][0]["party_id"], "C-20001");
    let by_order = exec(db, w.a, "prod", "party.list", json!({"order_id": "RET-02"}))
        .await
        .unwrap();
    assert_eq!(by_order["customers"][0]["party_id"], "C-20001");
    let party = exec(
        db,
        w.a,
        "prod",
        "party.read",
        json!({"party_id": "C-20001"}),
    )
    .await
    .unwrap();
    assert_eq!(party["name"], "Emma a");
    assert_eq!(party["postal_address"]["postcode"], "W1K 4HR");

    // payments + refund
    let payments = exec(
        db,
        w.a,
        "prod",
        "payment.list",
        json!({"order_id": "RET-01"}),
    )
    .await
    .unwrap();
    assert_eq!(payments["payment_id"], "PAY-1001");
    assert_eq!(payments["order_id"], "RET-01");
    assert_eq!(payments["status"], "captured");
    assert_eq!(payments["payments"].as_array().unwrap().len(), 1);
    let refunded = exec(
        db,
        w.a,
        "prod",
        "payment.refund",
        json!({"payment_id": "PAY-1001", "refund_reason": "wrong item"}),
    )
    .await
    .unwrap();
    let refund_id = refunded["payment_id"].as_str().unwrap().to_owned();
    assert!(refund_id.starts_with("REF-"), "{refunded}");
    assert_eq!(refunded["status"], "pending");
    assert_eq!(
        refunded["amount"],
        json!({"amount": "429.00", "currency": "EUR"})
    );
    assert!(refunded["expected_at"].as_str().unwrap().contains('T'));
    // the original is marked refunded and the refund row is in payment.list
    let after = exec(
        db,
        w.a,
        "prod",
        "payment.list",
        json!({"order_id": "RET-01"}),
    )
    .await
    .unwrap();
    let rows = after["payments"].as_array().unwrap();
    assert_eq!(rows.len(), 2);
    assert!(
        rows.iter()
            .any(|r| r["payment_id"] == "PAY-1001" && r["status"] == "refunded")
    );
    assert!(
        rows.iter()
            .any(|r| r["payment_id"] == refund_id.as_str() && r["direction"] == "refund")
    );
    // a second refund and a pending charge are invalid_state; missing is not_found
    assert_eq!(
        exec(
            db,
            w.a,
            "prod",
            "payment.refund",
            json!({"payment_id": "PAY-1001", "amount": "1.00"})
        )
        .await
        .unwrap_err()
        .code,
        "invalid_state"
    );
    assert_eq!(
        exec(
            db,
            w.a,
            "prod",
            "payment.refund",
            json!({"payment_id": "PAY-PEND-01"})
        )
        .await
        .unwrap_err()
        .code,
        "invalid_state"
    );
    assert_eq!(
        exec(
            db,
            w.a,
            "prod",
            "payment.refund",
            json!({"payment_id": "NOPE"})
        )
        .await
        .unwrap_err()
        .code,
        "not_found"
    );

    // contracts and documents
    let contract = exec(
        db,
        w.a,
        "prod",
        "contract.read",
        json!({"contract_id": "CON-1001"}),
    )
    .await
    .unwrap();
    assert_eq!(contract["contract_type"], "terms");
    assert_eq!(contract["terms_version"], "v2");
    let tc = exec(
        db,
        w.a,
        "prod",
        "contract.read{tc}",
        json!({"order_id": "RET-01"}),
    )
    .await
    .unwrap();
    assert_eq!(tc["terms_version"], "v2");
    assert_eq!(tc["url"], "https://example.test/terms/v2");
    let doc = exec(
        db,
        w.a,
        "prod",
        "document.read",
        json!({"document_id": "DOC-INV-1001"}),
    )
    .await
    .unwrap();
    assert_eq!(doc["kind"], "invoice");
    assert_eq!(doc["issue_date"], "2026-10-02");
    let invoice = exec(
        db,
        w.a,
        "prod",
        "document.read{invoice}",
        json!({"order_id": "RET-01"}),
    )
    .await
    .unwrap();
    assert_eq!(invoice["url"], "https://example.test/invoices/RET-01.pdf");

    // agent_runtime (the runner's role) has the grants + RLS the in-process executor uses
    let rt = common::runtime_pool(&w.e.owner).await;
    let via_runtime = exec(
        &rt,
        w.a,
        "prod",
        "order.read",
        json!({"order_id": "RET-01"}),
    )
    .await
    .unwrap();
    assert_eq!(via_runtime["order_id"], "RET-01");
    let cancelled_rt = exec(
        &rt,
        w.a,
        "prod",
        "order.cancel",
        json!({"order_id": "RET-04"}),
    )
    .await
    .unwrap();
    assert_eq!(cancelled_rt["status"], "cancelled");
}

fn runtime_req(tenant: Uuid, op: &str, env: Env, inputs: Value, outputs: &[&str]) -> OpRequest {
    OpRequest {
        tenant_id: tenant,
        job_id: Uuid::new_v4(),
        operation: op.to_owned(),
        env,
        inputs: m(inputs),
        outputs: outputs.iter().map(|s| (*s).to_owned()).collect(),
        idempotency_key: "erp-runtime-idem-1".to_owned(),
        actor: None,
        case_id: None,
    }
}

async fn run(
    x: &ConnectorExecutor,
    tenant: Uuid,
    op: &str,
    env: Env,
    inputs: Value,
    outputs: &[&str],
) -> agent_api::connectors::runtime::OpOutcome {
    x.execute(
        &runtime_req(tenant, op, env, inputs, outputs),
        &ResolvedTarget::Instance {
            instance_id: "platform-erp".into(),
        },
    )
    .await
}

#[tokio::test]
async fn runtime_executor_runs_platform_erp_through_field_maps() {
    let w = world().await;
    let (s, b) = install(&w, &w.im_a).await;
    assert_eq!(s, axum::http::StatusCode::OK, "{b}");
    seed_retail(&w.e, &w.im_a, "test", "rt").await;
    let x = ConnectorExecutor::new(w.e.state.clone());

    // order.read maps the flat canonical fields including placed_at/delivered_at
    let out = run(
        &x,
        w.a,
        "order.read",
        Env::Test,
        json!({"order_id": "RET-01"}),
        &[
            "status",
            "lines",
            "total",
            "delivery_type",
            "payment_method_ref",
            "customer_id",
            "customer_email",
            "delivery_postcode",
            "placed_at",
            "delivered_at",
        ],
    )
    .await;
    assert_eq!(out.state, OpState::Ok, "{:?}", out.outcome_code);
    assert_eq!(out.instance_id.as_deref(), Some("platform-erp"));
    assert_eq!(out.template.as_deref(), Some("platform_erp@1"));
    assert!(out.untrusted);
    assert_eq!(out.output["status"], "delivered");
    assert_eq!(out.output["customer_id"], "C-20001");
    assert_eq!(out.output["customer_email"], "emma.rt@example.test");
    assert_eq!(out.output["delivery_postcode"], "W1K 4HR");
    assert_eq!(out.output["placed_at"], "2026-10-02T09:14:00Z");
    assert_eq!(out.output["delivered_at"], "2026-10-07T13:40:00Z");
    assert_eq!(out.output["lines"].as_array().unwrap().len(), 2);

    // order.list maps $.orders[*] into columnar arrays
    let out = run(
        &x,
        w.a,
        "order.list",
        Env::Test,
        json!({"party_id": "C-20001"}),
        &["order_id", "status", "placed_at", "total"],
    )
    .await;
    assert_eq!(out.state, OpState::Ok);
    let ids = out.output["order_id"].as_array().unwrap();
    assert!(ids.iter().any(|v| v.as_str() == Some("RET-01")), "{ids:?}");
    assert_eq!(ids.len(), 3);

    // offering.list / party.list columnar mappings
    let out = run(
        &x,
        w.a,
        "offering.list",
        Env::Test,
        json!({"query": "rug"}),
        &[
            "offering_id",
            "name",
            "price",
            "availability",
            "stock_level",
        ],
    )
    .await;
    assert_eq!(out.state, OpState::Ok);
    assert_eq!(out.output["offering_id"], json!(["OFF-RUG-160"]));
    let out = run(
        &x,
        w.a,
        "party.list",
        Env::Test,
        json!({"email": "emma.rt@example.test"}),
        &["party_id", "roles"],
    )
    .await;
    assert_eq!(out.state, OpState::Ok);
    assert_eq!(out.output["party_id"], json!(["C-20001"]));
    assert_eq!(out.output["roles"], json!([["customer"]]));

    // delivery.read / by tracking ref
    let out = run(
        &x,
        w.a,
        "delivery.read",
        Env::Test,
        json!({"order_id": "RET-02"}),
        &[
            "status",
            "carrier",
            "tracking_ref",
            "expected_window",
            "address",
            "events",
        ],
    )
    .await;
    assert_eq!(out.state, OpState::Ok);
    assert_eq!(out.output["status"], "problem");
    assert_eq!(out.output["carrier"], "PostNL");
    assert_eq!(out.output["tracking_ref"], "3SDEMOLATE01");
    assert_eq!(out.output["expected_window"], "2026-10-20T17:00:00Z");
    assert_eq!(out.output["events"].as_array().unwrap().len(), 2);

    let out = run(
        &x,
        w.a,
        "delivery.read{by_tracking_ref}",
        Env::Test,
        json!({"tracking_ref": "3SDEMOLATE01"}),
        &["status", "carrier", "expected_window", "events"],
    )
    .await;
    assert_eq!(out.state, OpState::Ok);
    assert_eq!(out.output["status"], "problem");
    assert_eq!(out.output["carrier"], "PostNL");

    // redirect + report_problem
    let out = run(
        &x,
        w.a,
        "delivery.redirect",
        Env::Test,
        json!({"delivery_id": "SHP-LATE-01", "address": "9 New Road"}),
        &["status", "address"],
    )
    .await;
    assert_eq!(out.state, OpState::Ok);
    assert_eq!(out.output["address"], "9 New Road");
    let out = run(
        &x,
        w.a,
        "delivery.report_problem",
        Env::Test,
        json!({"delivery_id": "SHP-LATE-01", "problem": "late"}),
        &["case_id", "status"],
    )
    .await;
    assert_eq!(out.state, OpState::Ok);
    assert!(out.output["case_id"].as_str().unwrap().starts_with("PRB-"));
    assert_eq!(out.output["status"], "reported");

    // payment.list maps flat + order_id; payment.refund runs verify_read payment.list
    let out = run(
        &x,
        w.a,
        "payment.list",
        Env::Test,
        json!({"order_id": "RET-01"}),
        &[
            "payment_id",
            "direction",
            "amount",
            "method_ref",
            "status",
            "date",
            "customer_id",
            "customer_email",
            "delivery_postcode",
            "order_id",
        ],
    )
    .await;
    assert_eq!(out.state, OpState::Ok);
    assert_eq!(out.output["payment_id"], "PAY-1001");
    assert_eq!(out.output["order_id"], "RET-01");
    assert_eq!(out.output["customer_id"], "C-20001");
    assert_eq!(out.output["status"], "captured");
    let out = run(
        &x,
        w.a,
        "payment.refund",
        Env::Test,
        json!({"payment_id": "PAY-1001", "amount": "10.00", "refund_reason": "partial"}),
        &["status", "amount", "expected_at"],
    )
    .await;
    assert_eq!(
        out.state,
        OpState::Ok,
        "{:?} {:?}",
        out.outcome_code,
        out.detail
    );
    assert_eq!(out.verified, Some(true));
    assert_eq!(out.output["status"], "pending");
    assert_eq!(
        out.output["amount"],
        json!({"amount": "10.00", "currency": "EUR"})
    );
    assert!(out.output["expected_at"].is_string());

    // order.cancel runs verify_read order.read; order.modify maps status/lines/total
    let out = run(
        &x,
        w.a,
        "order.cancel",
        Env::Test,
        json!({"order_id": "RET-04", "reason": "not needed"}),
        &["status", "refund_expected"],
    )
    .await;
    assert_eq!(
        out.state,
        OpState::Ok,
        "{:?} {:?}",
        out.outcome_code,
        out.detail
    );
    assert_eq!(out.verified, Some(true));
    assert_eq!(out.output["status"], "cancelled");
    assert_eq!(out.output["refund_expected"], false);

    let out = run(
        &x,
        w.a,
        "order.modify",
        Env::Test,
        json!({"order_id": "RET-02", "delivery_address": "1 Side Street"}),
        &["status", "lines", "total"],
    )
    .await;
    assert_eq!(out.state, OpState::Ok);
    assert_eq!(out.output["status"], "in_transit");
    assert_eq!(
        out.output["total"],
        json!({"amount": "38.00", "currency": "EUR"})
    );

    // contract / document reads
    let out = run(
        &x,
        w.a,
        "contract.read",
        Env::Test,
        json!({"contract_id": "CON-1001"}),
        &["contract_type", "status", "terms_version", "accepted_at"],
    )
    .await;
    assert_eq!(out.state, OpState::Ok);
    assert_eq!(out.output["terms_version"], "v2");
    let out = run(
        &x,
        w.a,
        "contract.read{tc}",
        Env::Test,
        json!({"order_id": "RET-01"}),
        &["terms_version", "accepted_at", "url"],
    )
    .await;
    assert_eq!(out.state, OpState::Ok);
    assert_eq!(out.output["url"], "https://example.test/terms/v2");
    let out = run(
        &x,
        w.a,
        "document.read",
        Env::Test,
        json!({"document_id": "DOC-INV-1001"}),
        &["kind", "issue_date", "url"],
    )
    .await;
    assert_eq!(out.state, OpState::Ok);
    assert_eq!(out.output["kind"], "invoice");
    let out = run(
        &x,
        w.a,
        "document.read{invoice}",
        Env::Test,
        json!({"order_id": "RET-01"}),
        &["kind", "issue_date", "url"],
    )
    .await;
    assert_eq!(out.state, OpState::Ok);
    assert_eq!(
        out.output["url"],
        "https://example.test/invoices/RET-01.pdf"
    );

    // a missing record surfaces the canonical not_found code and an empty output
    let out = run(
        &x,
        w.a,
        "order.read",
        Env::Test,
        json!({"order_id": "NOPE"}),
        &["status"],
    )
    .await;
    assert_eq!(out.state, OpState::Error);
    assert_eq!(out.outcome_code.as_deref(), Some("not_found"));
    assert!(out.output.is_empty());
}

#[tokio::test]
async fn erp_tables_are_covered_by_tenant_erasure() {
    let e = common::env().await;
    let tables: Vec<String> = sqlx::query_scalar("SELECT unnest(agent_tenant_tables())")
        .fetch_all(&e.owner)
        .await
        .unwrap();
    for t in [
        "erp_party",
        "erp_offering",
        "erp_order",
        "erp_delivery",
        "erp_delivery_problem",
        "erp_payment",
        "erp_contract",
        "erp_document",
    ] {
        assert!(
            tables.iter().any(|x| x == t),
            "{t} in agent_tenant_tables()"
        );
    }
}

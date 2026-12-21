//! B8 T15 (second half) — discovery proposals: `discoveryState` signals / proposals / usage / runs, accept (a D54
//! draft only) and reject. Real Postgres 18 through the HTTP router as `agent_app`; the import and its clusters are
//! seeded as the owner (T14b writes them in production). The traffic-signal proposals (hand-over, knowledge, route)
//! need case / grounding / call history and are covered by their lane's signal readers' tests.
use agent_api::design::{self, DesignOf, DraftRef, JobRef};
use axum::http::StatusCode;
use serde_json::{Value, json};
use uuid::Uuid;

use crate::b8::discovery_import::{Fx, ok, refused, setup, uri};
use crate::common::design_contract::{self, ContractJob};
use crate::common::{self, TestEnv, get, send};

const EXT: &str = "support:gift_cards";

/// A classified import with two clusters: `c1` (a new activity) and `c2` (the same key again, to collide).
async fn seed(x: &Fx) -> String {
    let id: String = sqlx::query_scalar(
        "INSERT INTO discovery_import (tenant_id, job_id, file, rows, distinct_rows, status, done, coverage, \
                                       uploaded_by) \
         VALUES ($1, $2, 'tickets.csv', 200, 100, 'classified', 100, 0.8, 'u-designer') RETURNING id",
    )
    .bind(x.f.tenant)
    .bind(x.f.job.job_id)
    .fetch_one(&x.e.owner)
    .await
    .unwrap();
    for (cid, label, tickets, slug) in [
        ("c1", "Gift cards", 40, "gift_cards"),
        ("c2", "Gift card balance", 12, "gift_cards"),
    ] {
        sqlx::query(
            "INSERT INTO discovery_cluster (tenant_id, job_id, import_id, id, label, tickets, examples, \
                                            suggestion, drafted_tokens) \
             VALUES ($1, $2, $3, $4, $5, $6, '[\"Where is my gift card?\"]'::jsonb, $7, $8)",
        )
        .bind(x.f.tenant)
        .bind(x.f.job.job_id)
        .bind(&id)
        .bind(cid)
        .bind(label)
        .bind(tickets)
        .bind(json!({"kind": "tenant_extension", "stage": "support", "slug": slug, "label": label}))
        .bind(if cid == "c1" { 120 } else { 0 })
        .execute(&x.e.owner)
        .await
        .unwrap();
    }
    id
}

fn pid(import: &str, cluster: &str) -> String {
    format!("p-cl-{import}-{cluster}")
}

async fn state(x: &Fx) -> Value {
    ok(send(&x.e.app, get(&uri(&x.f, ""), Some(&x.designer))).await)
}

async fn accept(x: &Fx, id: &str) -> (StatusCode, Value) {
    send(
        &x.e.app,
        common::json(
            "POST",
            &uri(&x.f, &format!("/proposals/{id}/accept")),
            Some(&x.designer),
            json!({}),
        ),
    )
    .await
}

async fn reject(x: &Fx, id: &str, body: Value) -> (StatusCode, Value) {
    send(
        &x.e.app,
        common::json(
            "POST",
            &uri(&x.f, &format!("/proposals/{id}/reject")),
            Some(&x.designer),
            body,
        ),
    )
    .await
}

fn find<'a>(s: &'a Value, id: &str) -> &'a Value {
    s["proposals"]
        .as_array()
        .unwrap()
        .iter()
        .find(|p| p["id"] == id)
        .unwrap_or_else(|| panic!("no proposal {id}: {}", s["proposals"]))
}

async fn live_value(x: &Fx, key: &str) -> Option<Value> {
    let jr: JobRef = x.f.job_ref();
    let mut r = DraftRef::new();
    r.insert("key".into(), Value::String(key.into()));
    let mut tx = x.f.job.begin(&x.e.state.db).await.unwrap();
    let v = design::value(
        &mut tx,
        &x.e.state.design,
        &jr,
        &DesignOf::Live,
        "activity",
        &r,
    )
    .await
    .unwrap();
    tx.commit().await.unwrap();
    v
}

async fn ledger_keys(x: &Fx) -> Vec<String> {
    sqlx::query_scalar("SELECT key FROM draft_ledger WHERE job_id = $1 ORDER BY key")
        .bind(x.f.job.job_id)
        .fetch_all(&x.e.owner)
        .await
        .unwrap()
}

#[tokio::test]
async fn discovery_proposals_from_clusters_and_signals() {
    let x = setup().await;
    let empty = state(&x).await;
    assert_eq!(empty["proposals"], json!([]));
    let import = seed(&x).await;
    let s = state(&x).await;
    let p = find(&s, &pid(&import, "c1"));
    assert_eq!(p["kind"], "new_activity");
    assert_eq!(p["status"], "open");
    assert_eq!(p["activity"], EXT);
    assert_eq!(p["evidence"]["source"], "import");
    assert_eq!(p["evidence"]["count"], 40);
    assert_eq!(p["cluster"], "c1");
    assert_eq!(p["import_id"], import);
    assert_eq!(p["drafted"]["tokens"], 120);
    assert_eq!(p["change"]["page"], "J4");
    assert_eq!(p["change"]["keys"], json!([format!("journey:{EXT}")]));
    assert_eq!(
        s["proposals"].as_array().unwrap().len(),
        2,
        "{}",
        s["proposals"]
    );
    // ids are stable across reads
    assert_eq!(state(&x).await["proposals"], s["proposals"]);
    let sources: Vec<&str> = s["signals"]
        .as_array()
        .unwrap()
        .iter()
        .map(|g| g["source"].as_str().unwrap())
        .collect();
    assert_eq!(sources, ["import", "live", "knowledge_search", "shadow"]);
    assert_eq!(s["signals"][0]["active"], true);
    assert_eq!(s["signals"][0]["count"], 200);
    assert_eq!(s["usage"]["lines"], json!([]));
    assert_eq!(s["usage"]["tokens"], 0);
    assert_eq!(s["runs"], json!([]));
}

#[tokio::test]
async fn discovery_accept_writes_draft_only() {
    let x = setup().await;
    let import = seed(&x).await;
    let id = pid(&import, "c1");
    let s = ok(accept(&x, &id).await);
    let p = find(&s, &id);
    assert_eq!(p["status"], "draft");
    assert_eq!(p["decided_by"], "u-designer");
    // live unchanged; the draft carries the extension; the ledger has the row
    assert_eq!(live_value(&x, EXT).await, None);
    assert_eq!(ledger_keys(&x).await, [format!("journey:{EXT}")]);
    let kind: String = sqlx::query_scalar(
        "SELECT kind FROM job_overlay_row WHERE job_id = $1 AND object = 'activity' AND key = $2",
    )
    .bind(x.f.job.job_id)
    .bind(EXT)
    .fetch_one(&x.e.owner)
    .await
    .unwrap();
    assert_eq!(kind, "extension");
    // the cluster shows accepted on the import
    let c = s["imports"][0]["clusters"]
        .as_array()
        .unwrap()
        .iter()
        .find(|c| c["id"] == "c1")
        .unwrap();
    assert_eq!(c["state"], "accepted");
    assert_eq!(c["accepted_by"], "u-designer");
    let audit: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM audit_event WHERE action = 'discovery.proposal_accept'",
    )
    .fetch_one(&x.e.owner)
    .await
    .unwrap();
    assert_eq!(audit, 1);
}

#[tokio::test]
async fn discovery_decided_twice_409() {
    let x = setup().await;
    let import = seed(&x).await;
    let id = pid(&import, "c1");
    ok(accept(&x, &id).await);
    refused(
        accept(&x, &id).await,
        StatusCode::CONFLICT,
        "already_decided",
    );
    refused(
        reject(&x, &id, json!({"reason": "no"})).await,
        StatusCode::CONFLICT,
        "already_decided",
    );
    // the same activity from another cluster is already in the job
    refused(
        accept(&x, &pid(&import, "c2")).await,
        StatusCode::CONFLICT,
        "already_in_job",
    );
}

#[tokio::test]
async fn discovery_reject_needs_reason() {
    let x = setup().await;
    let import = seed(&x).await;
    let id = pid(&import, "c1");
    for body in [json!({}), json!({"reason": "   "})] {
        refused(
            reject(&x, &id, body).await,
            StatusCode::UNPROCESSABLE_ENTITY,
            "reason_required",
        );
    }
    let s = ok(reject(&x, &id, json!({"reason": " B2B goes through accounting "})).await);
    let p = find(&s, &id);
    assert_eq!(p["status"], "rejected");
    assert_eq!(p["reason"], "B2B goes through accounting");
    assert_eq!(ledger_keys(&x).await, Vec::<String>::new());
    refused(
        accept(&x, &id).await,
        StatusCode::CONFLICT,
        "already_decided",
    );
}

#[tokio::test]
async fn discovery_unknown_proposal_404() {
    let x = setup().await;
    seed(&x).await;
    refused(
        accept(&x, "nope").await,
        StatusCode::NOT_FOUND,
        "proposal_not_found",
    );
    refused(
        reject(&x, "nope", json!({"reason": "x"})).await,
        StatusCode::NOT_FOUND,
        "proposal_not_found",
    );
}

#[tokio::test]
async fn discovery_other_tenant_404() {
    let x = setup().await;
    let import = seed(&x).await;
    let (f2, token2) = crate::b8::discovery_import::other(&x).await;
    let id = pid(&import, "c1");
    let uri2 = format!(
        "/api/jobs/{}/discovery/proposals/{id}/accept",
        f2.job.job_key
    );
    let (s, b) = send(
        &x.e.app,
        common::json("POST", &uri2, Some(&token2), json!({})),
    )
    .await;
    assert_eq!(s, StatusCode::NOT_FOUND, "{b}");
    assert_eq!(b["error"]["code"], "proposal_not_found", "{b}");
    // and the other tenant's state shows none of ours
    let (s, b) = send(
        &x.e.app,
        get(
            &format!("/api/jobs/{}/discovery", f2.job.job_key),
            Some(&token2),
        ),
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{b}");
    assert_eq!(b["proposals"], json!([]));
}

#[tokio::test]
async fn discovery_accept_needs_job_designer() {
    let x = setup().await;
    let import = seed(&x).await;
    crate::common::insert_user(&x.e.owner, "u-obs", x.f.tenant, "tenant_user").await;
    let obs = crate::common::person("u-obs", &[]);
    let (s, b) = send(
        &x.e.app,
        common::json(
            "POST",
            &uri(&x.f, &format!("/proposals/{}/accept", pid(&import, "c1"))),
            Some(&obs),
            json!({}),
        ),
    )
    .await;
    assert_eq!(s, StatusCode::FORBIDDEN, "{b}");
}

// ---- operation_route proposals: truthful signal and only proposable routes ---------------------------------------

struct RouteFx {
    e: TestEnv,
    f: ContractJob,
    designer: String,
}

/// A job on the `ops_world` template (expected operations include `order.read`, `order.list`, `order.cancel` and
/// `document.read`), a designer of its tenant, and no connector routes beyond `publishable`'s required Production rows.
async fn route_setup() -> RouteFx {
    let e = common::env().await;
    let tpl = crate::ops_world::template(&e).await;
    let f = design_contract::new_job_for_on(&e, Uuid::new_v4(), tpl).await;
    common::insert_user(&e.owner, "u-route-designer", f.tenant, "job_designer").await;
    RouteFx {
        designer: common::person("u-route-designer", &[]),
        f,
        e,
    }
}

async fn route_state(x: &RouteFx) -> Value {
    ok(send(&x.e.app, get(&uri(&x.f, ""), Some(&x.designer))).await)
}

async fn route_accept(x: &RouteFx, id: &str) -> (StatusCode, Value) {
    send(
        &x.e.app,
        common::json(
            "POST",
            &uri(&x.f, &format!("/proposals/{id}/accept")),
            Some(&x.designer),
            json!({}),
        ),
    )
    .await
}

fn proposal_ids(s: &Value) -> Vec<&str> {
    s["proposals"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|p| p["id"].as_str())
        .collect()
}

fn find_proposal<'a>(s: &'a Value, id: &str) -> Option<&'a Value> {
    s["proposals"]
        .as_array()
        .unwrap()
        .iter()
        .find(|p| p["id"] == id)
}

/// Publish the platform template `route_shop@1` implementing the three `order` ops, and the tenant instances on it.
async fn publish_shop(e: &TestEnv) {
    let ops = [
        common::platform::Op::star("order", "read"),
        common::platform::Op::star("order", "list"),
        common::platform::Op::star("order", "cancel"),
    ];
    common::platform::publish_template(e, "route_shop", "1", &ops)
        .await
        .unwrap();
}

async fn insert_instance(e: &TestEnv, tenant: Uuid, id: &str, env: &str, stub: bool) {
    sqlx::query(
        "INSERT INTO connector_instance (tenant_id, id, label, template_scope, template_key, template_version, env, \
                                         base_url, stub, status, created_by) \
         VALUES ($1, $2, $2, 'platform', 'route_shop', '1', $3, $4, $5, 'ok', 'test')",
    )
    .bind(tenant)
    .bind(id)
    .bind(env)
    .bind(if stub {
        "stub://route_shop".to_owned()
    } else {
        "https://shop.example.com".to_owned()
    })
    .bind(stub)
    .execute(&e.owner)
    .await
    .unwrap();
}

/// Upsert a draft route row of `x`'s job (`variant = '*'`).
async fn insert_route(
    x: &RouteFx,
    object: &str,
    verb: &str,
    env: &str,
    kind: &str,
    instance: Option<&str>,
) {
    sqlx::query(
        "INSERT INTO operation_route (tenant_id, job_id, object, verb, variant, env, target_kind, instance_id, \
                                      updated_by) \
         VALUES ($1, $2, $3, $4, '*', $5, $6, $7, 'test') \
         ON CONFLICT (tenant_id, job_id, object, verb, variant, env) \
         DO UPDATE SET target_kind = EXCLUDED.target_kind, instance_id = EXCLUDED.instance_id",
    )
    .bind(x.f.tenant)
    .bind(x.f.job.job_id)
    .bind(object)
    .bind(verb)
    .bind(env)
    .bind(kind)
    .bind(instance)
    .execute(&x.e.owner)
    .await
    .unwrap();
}

/// `n` `not_offered` calls of `op` on `env` (Production: no `draft_rev`; Test: `draft_rev = 1`).
async fn seed_unrouted(x: &RouteFx, op: &str, env: &str, n: usize) {
    for _ in 0..n {
        sqlx::query(
            "INSERT INTO operation_call (tenant_id, job_id, call_id, operation, route, env, state, outcome_code, \
                                         started_at, finished_at, initiator, draft_rev) \
             VALUES ($1, $2, $3, $4, 'not_offered', $5, 'error', 'not_offered', now(), now(), 'runner@test', $6)",
        )
        .bind(x.f.tenant)
        .bind(x.f.job.job_id)
        .bind(format!("opc_{}", Uuid::now_v7()))
        .bind(op)
        .bind(env)
        .bind(if env == "test" { Some(1i64) } else { None })
        .execute(&x.e.owner)
        .await
        .unwrap();
    }
}

async fn route_rows(x: &RouteFx, object: &str, verb: &str) -> Vec<(String, String, String)> {
    sqlx::query_as(
        "SELECT env, target_kind, COALESCE(instance_id, '') FROM operation_route \
          WHERE tenant_id = $1 AND job_id = $2 AND object = $3 AND verb = $4 ORDER BY env",
    )
    .bind(x.f.tenant)
    .bind(x.f.job.job_id)
    .bind(object)
    .bind(verb)
    .fetch_all(&x.e.owner)
    .await
    .unwrap()
}

#[tokio::test]
async fn route_proposal_counts_production_calls_only_and_accepts_a_routable_op() {
    let x = route_setup().await;
    publish_shop(&x.e).await;
    insert_instance(&x.e, x.f.tenant, "shop-test", "test", true).await;
    insert_instance(&x.e, x.f.tenant, "shop-prod", "prod", false).await;
    // order.list is routed on prod (so only test needs a route); order.read on test is the sibling to copy
    insert_route(&x, "order", "list", "prod", "instance", Some("shop-prod")).await;
    insert_route(&x, "order", "read", "test", "instance", Some("shop-test")).await;

    // three test calls and two prod calls: test traffic is not a discovery signal and prod is below MIN_SIGNAL
    seed_unrouted(&x, "order.list", "test", 3).await;
    seed_unrouted(&x, "order.list", "prod", 2).await;
    let s = route_state(&x).await;
    assert!(
        !proposal_ids(&s).contains(&"p-rt-order.list"),
        "test calls must not make a route proposal: {}",
        s["proposals"]
    );

    // one more prod call reaches MIN_SIGNAL; evidence counts the prod calls only and says what it measured
    seed_unrouted(&x, "order.list", "prod", 1).await;
    let s = route_state(&x).await;
    let p = find_proposal(&s, "p-rt-order.list")
        .unwrap_or_else(|| panic!("no p-rt-order.list: {}", s["proposals"]));
    assert_eq!(p["kind"], "operation_route");
    assert_eq!(p["evidence"]["source"], "live");
    assert_eq!(p["evidence"]["count"], 3);
    assert_eq!(p["evidence"]["unit"], "calls");
    assert_eq!(p["evidence"]["window"], "last 30 days \u{b7} prod");
    assert_eq!(
        p["evidence"]["metric"],
        "3 calls to order.list found no route"
    );
    assert_eq!(p["change"]["page"], "J6");
    assert_eq!(p["change"]["keys"], json!(["route:order.list:test"]));
    assert_eq!(p["change"]["live"], "not offered");
    assert_eq!(p["change"]["draft"], "routed like its sibling on test");

    // accepting the proposal writes only the test route, copying the test sibling's instance
    let s = ok(route_accept(&x, "p-rt-order.list").await);
    let p = find_proposal(&s, "p-rt-order.list").expect("decided proposal stays visible");
    assert_eq!(p["status"], "draft");
    assert_eq!(
        route_rows(&x, "order", "list").await,
        [
            (
                "prod".to_owned(),
                "instance".to_owned(),
                "shop-prod".to_owned()
            ),
            (
                "test".to_owned(),
                "instance".to_owned(),
                "shop-test".to_owned()
            ),
        ]
    );
}

#[tokio::test]
async fn route_proposal_copies_a_production_sibling_for_production() {
    let x = route_setup().await;
    publish_shop(&x.e).await;
    insert_instance(&x.e, x.f.tenant, "shop-prod", "prod", false).await;
    // order.list is already routed on test; on prod order.read is the sibling to copy
    insert_route(&x, "order", "list", "test", "agent_cases", None).await;
    insert_route(&x, "order", "read", "prod", "instance", Some("shop-prod")).await;
    seed_unrouted(&x, "order.list", "prod", 3).await;
    let s = route_state(&x).await;
    let p = find_proposal(&s, "p-rt-order.list").expect("prod route proposal");
    assert_eq!(p["change"]["keys"], json!(["route:order.list:prod"]));
    assert_eq!(p["change"]["draft"], "routed like its sibling on prod");
    let s = ok(route_accept(&x, "p-rt-order.list").await);
    let p = find_proposal(&s, "p-rt-order.list").unwrap();
    assert_eq!(p["status"], "draft");
    assert_eq!(
        route_rows(&x, "order", "list").await,
        [
            (
                "prod".to_owned(),
                "instance".to_owned(),
                "shop-prod".to_owned()
            ),
            ("test".to_owned(), "agent_cases".to_owned(), String::new()),
        ]
    );
}

#[tokio::test]
async fn route_proposal_is_not_emitted_without_a_copyable_sibling() {
    let x = route_setup().await;
    // no routes for object order at all: accept would answer 409 no_routing
    seed_unrouted(&x, "order.list", "prod", 3).await;
    let s = route_state(&x).await;
    assert!(
        !proposal_ids(&s).contains(&"p-rt-order.list"),
        "no sibling route exists to copy: {}",
        s["proposals"]
    );
    // even with a sibling on test only, prod still has none to copy (accept would answer no_route_row)
    publish_shop(&x.e).await;
    insert_instance(&x.e, x.f.tenant, "shop-test", "test", true).await;
    insert_route(&x, "order", "read", "test", "instance", Some("shop-test")).await;
    let s = route_state(&x).await;
    assert!(
        !proposal_ids(&s).contains(&"p-rt-order.list"),
        "an unrouted env without a sibling cannot be accepted: {}",
        s["proposals"]
    );
}

#[tokio::test]
async fn route_proposal_requires_a_sibling_instance_implementing_the_op() {
    let x = route_setup().await;
    publish_shop(&x.e).await;
    insert_instance(&x.e, x.f.tenant, "shop-test", "test", true).await;
    insert_instance(&x.e, x.f.tenant, "shop-prod", "prod", false).await;
    // order.list routed on prod, so only test is unrouted
    insert_route(&x, "order", "list", "prod", "instance", Some("shop-prod")).await;
    seed_unrouted(&x, "order.list", "prod", 3).await;

    // sibling route to a non-instance target: cannot supply an instance
    insert_route(&x, "order", "read", "test", "agent_cases", None).await;
    let s = route_state(&x).await;
    assert!(
        !proposal_ids(&s).contains(&"p-rt-order.list"),
        "agent_cases sibling cannot supply a target: {}",
        s["proposals"]
    );

    // sibling route to an instance whose template does not implement order.list
    let partial = [common::platform::Op::star("order", "read")];
    common::platform::publish_template(&x.e, "route_partial", "1", &partial)
        .await
        .unwrap();
    sqlx::query(
        "INSERT INTO connector_instance (tenant_id, id, label, template_scope, template_key, template_version, env, \
                                         base_url, stub, status, created_by) \
         VALUES ($1, 'partial-test', 'Partial', 'platform', 'route_partial', '1', 'test', 'stub://route_partial', true, \
                 'ok', 'test')",
    )
    .bind(x.f.tenant)
    .execute(&x.e.owner)
    .await
    .unwrap();
    insert_route(
        &x,
        "order",
        "read",
        "test",
        "instance",
        Some("partial-test"),
    )
    .await;
    let s = route_state(&x).await;
    assert!(
        !proposal_ids(&s).contains(&"p-rt-order.list"),
        "a sibling instance not implementing the op cannot supply a target: {}",
        s["proposals"]
    );

    // the same sibling pointing at the implementing test instance makes the proposal acceptable again
    insert_route(&x, "order", "read", "test", "instance", Some("shop-test")).await;
    let s = route_state(&x).await;
    let p = find_proposal(&s, "p-rt-order.list").expect("routable proposal");
    assert_eq!(p["evidence"]["count"], 3);
}

//! Tenant-services v1 close-out follow-ups (agent#252): RFC 9457 `/api/services` errors, transient DNS
//! failures, DNS resolution outside transactions, draft probes, decision-model-only gates/judge, registration
//! settings, the bare `internal` host, and model-less endpoint resolution.
use std::collections::HashMap;
use std::future::Future;
use std::pin::Pin;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use agent_api::design::{DesignOf, JobRef};
use agent_api::job_design::gates::engine::{self, EvalInput, UsageBy};
use agent_api::job_design::gates::evaluate::Outcome;
use agent_api::job_design::types::{
    EffGateQuestion, GateAction, GateDecision, GateFail, GatePoint, QuestionOrigin,
};
use agent_api::services::{self, policy};
use agent_api::tenancy::begin_scoped;
use agent_api::validation::judge::{self, Judge, Question, Says};
use axum::Router;
use axum::http::StatusCode;
use axum::response::IntoResponse;
use axum::routing::post;
use base64::Engine as _;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use tower::ServiceExt;
use uuid::Uuid;

use crate::common;

const ADMIN: &str = "u-admin";

fn with_keys(vars: &mut HashMap<String, String>) {
    let key = base64::engine::general_purpose::STANDARD.encode([9u8; 32]);
    vars.insert(
        "PROVIDER_SECRET_KEYS".to_string(),
        format!(r#"{{"p1":"{key}"}}"#),
    );
    vars.insert("PROVIDER_SECRET_KEY_CURRENT".to_string(), "p1".to_string());
}

async fn world() -> (common::TestEnv, Uuid, String) {
    let tenant = Uuid::new_v4();
    let e = common::env_with(with_keys).await;
    common::insert_tenant(&e.owner, tenant, &format!("Followup {tenant}")).await;
    common::insert_user(&e.owner, ADMIN, tenant, "tenant_admin").await;
    common::insert_user(&e.owner, "u-observer-252", tenant, "tenant_user").await;
    let admin = common::person(ADMIN, &[]);
    (e, tenant, admin)
}

async fn call(
    e: &common::TestEnv,
    method: &str,
    uri: &str,
    token: &str,
    body: Value,
) -> (StatusCode, Value) {
    common::send(&e.app, common::json(method, uri, Some(token), body)).await
}

async fn raw_call(
    e: &common::TestEnv,
    method: &str,
    uri: &str,
    token: &str,
    body: Value,
) -> (StatusCode, String, Value) {
    let req = common::json(method, uri, Some(token), body);
    let resp = e.app.clone().oneshot(req).await.expect("router");
    let status = resp.status();
    let content_type = resp
        .headers()
        .get(axum::http::header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("")
        .to_string();
    let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
        .await
        .expect("body");
    let body = serde_json::from_slice(&bytes).expect("JSON problem body");
    (status, content_type, body)
}

/// @verify=TSA2.1.1
#[tokio::test]
async fn services_error_is_an_rfc9457_problem() {
    let (e, _tenant, admin) = world().await;
    let (status, content_type, body) =
        raw_call(&e, "PUT", "/api/services/llm_medium", &admin, json!({})).await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    assert_eq!(content_type, "application/problem+json");
    assert_eq!(body["type"], "missing_required_field", "{body}");
    assert_eq!(body["title"], "Unprocessable Entity", "{body}");
    assert_eq!(body["status"], 422, "{body}");
    assert!(body["detail"].as_str().is_some(), "{body}");
    assert_eq!(
        body["errors"][0]["code"], "missing_required_field",
        "{body}"
    );
    assert!(body.get("code").is_none(), "old shape gone: {body}");
    assert!(body.get("fields").is_none(), "old shape gone: {body}");

    // The role guard, unknown service and bad body take the same problem shape.
    let observer = common::person("u-observer-252", &[]);
    let (status, content_type, body) =
        raw_call(&e, "GET", "/api/services", &observer, json!({})).await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
    assert_eq!(content_type, "application/problem+json");
    assert_eq!(body["type"], "forbidden", "{body}");
    assert_eq!(body["title"], "Forbidden", "{body}");
    let (status, content_type, body) =
        raw_call(&e, "GET", "/api/services/nope", &admin, json!({})).await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    assert_eq!(content_type, "application/problem+json");
    assert_eq!(body["type"], "unknown_service", "{body}");
    let (status, content_type, body) =
        raw_call(&e, "PUT", "/api/services/llm_medium", &admin, json!(0)).await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    assert_eq!(content_type, "application/problem+json");
    assert_eq!(body["type"], "invalid_field", "{body}");
}

/// @verify=TSA2.1.3
#[tokio::test]
async fn contract_files_match_the_new_catalogue_pin() {
    let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../docs/contracts/tenant-services/v1");
    let bytes = std::fs::read(dir.join("catalogue.json")).expect("catalogue.json");
    let mut h = Sha256::new();
    h.update(&bytes);
    assert_eq!(
        hex::encode(h.finalize()),
        "ec6699b7f134a52332d69ad1f856756b784da0302c0b93652c61a1e1ee1373db"
    );
    assert_eq!(
        services::contract_sha256(bytes.as_slice()),
        "ec6699b7f134a52332d69ad1f856756b784da0302c0b93652c61a1e1ee1373db"
    );
    let contract = std::fs::read_to_string(dir.join("contract.md")).expect("contract.md");
    assert!(
        contract.contains("ec6699b7f134a52332d69ad1f856756b784da0302c0b93652c61a1e1ee1373db"),
        "contract.md pins the new catalogue"
    );
    let policy_bytes =
        std::fs::read(dir.join("destination-policy.json")).expect("destination-policy");
    let mut h = Sha256::new();
    h.update(&policy_bytes);
    assert_eq!(
        hex::encode(h.finalize()),
        "dbc6f095fb67fb3c70e08a050d7e4c97c9e8642db2d876ebc7ccc4ffcaa14f0f"
    );
    assert!(
        contract.contains("dbc6f095fb67fb3c70e08a050d7e4c97c9e8642db2d876ebc7ccc4ffcaa14f0f"),
        "contract.md pins the new destination policy"
    );
}

async fn outbox_slots(e: &common::TestEnv, tenant: Uuid) -> Vec<(String, Value)> {
    sqlx::query_as(
        "SELECT status::text, payload FROM provision_outbox \
          WHERE tenant_id = $1 AND target = 'strata_rag' AND op = 'connections_put' \
          ORDER BY created_at, id",
    )
    .bind(tenant)
    .fetch_all(&e.owner)
    .await
    .unwrap()
}

/// @verify=TSA2.2.1
#[tokio::test]
async fn save_with_unresolved_destination_keeps_registration_and_pending_push() {
    let (e, tenant, admin) = world().await;
    let host = format!("transient-{}.example", Uuid::new_v4().simple());
    policy::allow_test_host_resolution(&host, &["93.184.216.34".parse().unwrap()]);
    let body = json!({
        "destination_url": format!("https://{host}/v1"),
        "provider": "acme",
        "api_format": "openai_chat",
        "model": "m1",
        "token": "slot-secret"
    });
    let (s, b) = call(&e, "PUT", "/api/services/llm_medium", &admin, body.clone()).await;
    assert_eq!(s, StatusCode::OK, "{b}");
    // A synced baseline and a pending push for the slot.
    sqlx::query(
        "INSERT INTO tenant_service_slot_state \
            (tenant_id, slot, pushed_version, pushed_fpr, pushed_at, observed_fpr, observed, observed_at) \
         VALUES ($1, 'chat', 1, 'pushedfpr0000000', now(), 'pushedfpr0000000', \
                 jsonb_build_object('source', 'tenant', 'model', 'm1'), now()) \
         ON CONFLICT (tenant_id, slot) DO NOTHING",
    )
    .bind(tenant)
    .execute(&e.owner)
    .await
    .unwrap();
    let before = outbox_slots(&e, tenant).await;
    assert!(
        before.iter().any(|(status, p)| status == "pending"
            && p["slots"][0]["slot"] == "chat"
            && p["slots"][0]["configured"] == true),
        "pending push before: {before:?}"
    );

    // The resolver now fails for the host: a save is transient, not a permanent skip.
    policy::fail_test_host_resolution(&host);
    let mut again = body;
    again["model"] = json!("m2");
    let (s, b) = call(&e, "PUT", "/api/services/llm_medium", &admin, again).await;
    assert_eq!(s, StatusCode::OK, "{b}");
    assert_eq!(b["model"], "m2", "{b}");

    let rows = outbox_slots(&e, tenant).await;
    let removals: Vec<&Value> = rows
        .iter()
        .filter_map(|(_, p)| p["slots"].as_array())
        .flatten()
        .filter(|s| s["configured"] == false)
        .collect();
    assert!(removals.is_empty(), "no removal enqueued: {rows:?}");
    assert!(
        rows.iter().any(|(status, p)| status == "pending"
            && p["slots"][0]["slot"] == "chat"
            && p["slots"][0]["configured"] == true
            && p["slots"][0]["model"] == "m2"),
        "pending push stays queued: {rows:?}"
    );
    let kept: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM tenant_service_endpoint WHERE tenant_id = $1 AND service = 'llm_medium'",
    )
    .bind(tenant)
    .fetch_one(&e.owner)
    .await
    .unwrap();
    assert_eq!(kept, 1, "the registration is kept");
}

/// @verify=TSA2.2.2
#[tokio::test]
async fn delete_removes_synced_slot_despite_unresolved_dns() {
    let (e, tenant, admin) = world().await;
    let host = format!("delete-dns-{}.example", Uuid::new_v4().simple());
    policy::allow_test_host_resolution(&host, &["93.184.216.34".parse().unwrap()]);
    let (s, b) = call(
        &e,
        "PUT",
        "/api/services/llm_medium",
        &admin,
        json!({
            "destination_url": format!("https://{host}/v1"),
            "provider": "acme",
            "api_format": "openai_chat",
            "model": "m",
            "token": "slot-secret"
        }),
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{b}");
    // The push succeeded and left a synced baseline.
    sqlx::query(
        "UPDATE provision_outbox SET status = 'succeeded', completed_at = now() \
          WHERE tenant_id = $1 AND target = 'strata_rag' AND op = 'connections_put'",
    )
    .bind(tenant)
    .execute(&e.owner)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO tenant_service_slot_state \
            (tenant_id, slot, pushed_version, pushed_fpr, pushed_at, observed_fpr, observed, observed_at) \
         VALUES ($1, 'chat', 1, 'pushedfpr0000000', now(), 'pushedfpr0000000', \
                 jsonb_build_object('source', 'tenant', 'model', 'm'), now()) \
         ON CONFLICT (tenant_id, slot) DO UPDATE \
            SET pushed_fpr = EXCLUDED.pushed_fpr, observed = EXCLUDED.observed",
    )
    .bind(tenant)
    .execute(&e.owner)
    .await
    .unwrap();

    policy::fail_test_host_resolution(&host);
    let (s, b) = call(&e, "DELETE", "/api/services/llm_medium", &admin, json!({})).await;
    assert_eq!(s, StatusCode::OK, "{b}");
    let rows = outbox_slots(&e, tenant).await;
    let removal = rows
        .iter()
        .find(|(status, p)| {
            status == "pending"
                && p["slots"].as_array().is_some_and(|s| {
                    s.iter()
                        .any(|x| x["slot"] == "chat" && x["configured"] == false)
                })
        })
        .unwrap_or_else(|| panic!("removal push queued from the baseline: {rows:?}"));
    let entry = &removal.1["slots"][0];
    assert_eq!(entry["slot"], "chat", "{entry}");
    assert_eq!(entry["configured"], false, "{entry}");
    assert!(entry["base_url"].is_null(), "{entry}");
    let gone: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM tenant_service_endpoint WHERE tenant_id = $1 AND service = 'llm_medium'",
    )
    .bind(tenant)
    .fetch_one(&e.owner)
    .await
    .unwrap();
    assert_eq!(gone, 0);
}

/// @verify=TSA2.3.1
#[tokio::test]
async fn slot_host_is_resolved_before_the_transaction() {
    let (e, _tenant, admin) = world().await;
    let host = format!("tx-probe-{}.example", Uuid::new_v4().simple());
    policy::allow_test_host_resolution(&host, &["93.184.216.34".parse().unwrap()]);
    let seen: Arc<Mutex<Vec<i64>>> = Arc::new(Mutex::new(Vec::new()));
    {
        let owner = e.owner.clone();
        let target = host.clone();
        let seen = seen.clone();
        policy::set_test_host_resolution_probe(move |h| {
            let owner = owner.clone();
            let target = target.clone();
            let seen = seen.clone();
            Box::pin(async move {
                if h != target {
                    return;
                }
                let open: i64 = sqlx::query_scalar(
                    "SELECT count(*) FROM pg_stat_activity \
                      WHERE datname = current_database() AND usename = 'agent_app' \
                        AND pid <> pg_backend_pid() AND xact_start IS NOT NULL",
                )
                .fetch_one(&owner)
                .await
                .unwrap();
                seen.lock().unwrap().push(open);
            }) as Pin<Box<dyn Future<Output = ()> + Send>>
        });
    }
    let (s, b) = call(
        &e,
        "PUT",
        "/api/services/llm_medium",
        &admin,
        json!({
            "destination_url": format!("https://{host}/v1"),
            "provider": "acme",
            "api_format": "openai_chat",
            "model": "m",
            "token": "slot-secret"
        }),
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{b}");
    let (s, b) = call(&e, "DELETE", "/api/services/llm_medium", &admin, json!({})).await;
    assert_eq!(s, StatusCode::OK, "{b}");
    let checks = seen.lock().unwrap().clone();
    assert!(
        checks.len() >= 2,
        "the resolver ran on save and delete: {checks:?}"
    );
    assert!(
        checks.iter().all(|&open| open == 0),
        "no agent_app transaction was open during host resolution: {checks:?}"
    );
}

/// @verify=TSA2.4.1
#[tokio::test]
async fn draft_probe_uses_standard_dependency_token() {
    let fake = common::strata_fake::start().await;
    let tenant = Uuid::new_v4();
    let e = common::env_with(|v| {
        with_keys(v);
        fake.env(&[tenant], v);
    })
    .await;
    common::insert_tenant(&e.owner, tenant, &format!("Probe {tenant}")).await;
    common::insert_user(&e.owner, ADMIN, tenant, "tenant_admin").await;
    let admin = common::person(ADMIN, &[]);
    common::services::allow_loopback_url(&fake.rag_url);

    // No stored row and no draft destination/token: the probe targets the deployment standard
    // dependency with its standard token. A draft api_format marks the source `draft` (PROBE-2).
    let (s, b) = call(
        &e,
        "POST",
        "/api/services/strata_rag/test",
        &admin,
        json!({"api_format": "native"}),
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{b}");
    assert_eq!(b["source"], "draft", "{b}");
    assert_eq!(b["state"], "reachable", "{b}");
    let token = common::strata_fake::rag_token(tenant);
    let reqs = fake.rag_requests();
    let health = reqs
        .iter()
        .find(|r| r.path == "/health")
        .unwrap_or_else(|| panic!("deployment URL was probed: {reqs:?}"));
    assert_eq!(
        health.token.as_deref(),
        Some(token.as_str()),
        "the probe carries the standard-dependency token"
    );

    // A stored tenant override probed with no draft field keeps `source: tenant` and probes the
    // stored tenant URL with its own token; a draft field marks `source: draft` but still targets the
    // stored row.
    let (s, b) = call(
        &e,
        "PUT",
        "/api/services/strata_rag",
        &admin,
        json!({"destination_url": fake.rag_url, "token": "tenant-probe-token"}),
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{b}");
    assert_eq!(b["source"], "tenant", "{b}");
    let before = fake.rag_requests().len();
    let (s, b) = call(
        &e,
        "POST",
        "/api/services/strata_rag/test",
        &admin,
        json!({}),
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{b}");
    assert_eq!(b["source"], "tenant", "{b}");
    assert_eq!(b["state"], "reachable", "{b}");
    let (s, b) = call(
        &e,
        "POST",
        "/api/services/strata_rag/test",
        &admin,
        json!({"api_format": "native"}),
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{b}");
    assert_eq!(b["source"], "draft", "{b}");
    assert_eq!(b["state"], "reachable", "{b}");
    let reqs = fake.rag_requests();
    let health = reqs[before..]
        .iter()
        .find(|r| r.path == "/health")
        .unwrap_or_else(|| panic!("the stored tenant URL was probed: {reqs:?}"));
    assert_eq!(
        health.token.as_deref(),
        Some("tenant-probe-token"),
        "the probe carries the stored tenant token"
    );
}

/// @verify=TSA2.4.2
#[tokio::test]
async fn draft_probe_disallowed_url_is_destination_not_allowed() {
    let (e, _tenant, admin) = world().await;
    let (s, b) = call(
        &e,
        "POST",
        "/api/services/strata_rag/test",
        &admin,
        json!({"destination_url": "https://127.0.0.1/v1"}),
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{b}");
    assert_eq!(b["state"], "destination_not_allowed", "{b}");
    assert_ne!(b["state"], "unconfigured", "{b}");
}

fn gate_question() -> EffGateQuestion {
    let rule = json!({
        "fire_when": "gte",
        "threshold": 0.5,
        "fire_values": null,
        "min_confidence": null
    });
    serde_json::from_value(json!({
        "key": "Q1",
        "group": "base",
        "layer": "base",
        "point": "R1",
        "type": "noul",
        "question": "Should this be handed over?",
        "options": [
            {"key": "true", "label": "true", "description": "Yes", "generated": false,
             "base_label": "true", "hidden": false, "refined": false, "verdicts": 0},
            {"key": "false", "label": "false", "description": "No", "generated": false,
             "base_label": "false", "hidden": false, "refined": false, "verdicts": 0}
        ],
        "generated_from": null, "threshold": "", "threshold_value": null,
        "fail": "closed", "safety": true, "effect": "", "rule": rule.clone(),
        "action": "handover", "tools": null, "origin": "platform", "updated_by": null,
        "updated_at": "2026-10-22T00:00:00Z", "base_threshold_value": null,
        "threshold_refined": false, "base_rule": rule, "rule_refined": false,
        "stats": {"verdicts_7d": 0, "fail_open": 0, "fail_closed": 0, "below_threshold": 0,
                  "latency_p50_ms": null, "latency_p95_ms": null, "timeouts": 0}
    }))
    .expect("EffGateQuestion")
}

/// The live base R1 gate set (`w1-platform-gates-before.json`): keys, fail policy and actions as deployed.
fn base_r1_questions() -> Vec<EffGateQuestion> {
    let mut out = Vec::new();
    for (key, fail, action) in [
        ("F1", GateFail::Open, GateAction::Block),
        ("F2", GateFail::Open, GateAction::Block),
        ("F3", GateFail::Closed, GateAction::Block),
        ("F5", GateFail::Closed, GateAction::Block),
        ("F7", GateFail::Open, GateAction::Block),
        ("GCOMMIT", GateFail::Open, GateAction::Annotate),
        ("GPIILEAK", GateFail::Closed, GateAction::Handover),
        ("GUBCLAIM", GateFail::Closed, GateAction::Handover),
        ("IS6", GateFail::Closed, GateAction::Block),
    ] {
        let mut q = gate_question();
        q.key = key.to_owned();
        q.fail = fail;
        q.action = action;
        out.push(q);
    }
    out
}

/// R1 outage contract: an R1 decision-model outage over the live base set or the platform set F1/F2/F3/F5/F7
/// resolves `FailedClosed` handover over every closed question that was asked (F3, F5; plus GPIILEAK, GUBCLAIM,
/// IS6 on the base set) — never a `FailedOpen` allow over a closed question, never a deterministic safe proof and
/// never an `llm_small` fallback. A tenant closed question keeps its `FailedClosed` handover.
#[tokio::test]
async fn r1_outage_base_set_fails_closed_over_every_closed_question() {
    let decision_app = Router::new().route(
        "/v1/systemone",
        post(|| async {
            (
                StatusCode::SERVICE_UNAVAILABLE,
                axum::Json(json!({"detail": "down"})),
            )
        }),
    );
    let dl = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let decision_base = format!("http://{}", dl.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(dl, decision_app).await.unwrap() });

    let tenant = Uuid::new_v4();
    let e = common::env_with(with_keys).await;
    let f = common::design_contract::new_job_for(&e, tenant).await;
    common::services::decision_model(&e, tenant, &decision_base, "jev-test", "laya-key").await;
    let job = f.job_ref();
    let base = base_r1_questions();
    let state = json!({
        "reply": "That's a fair question. What made you curious about it?",
        "operations": [],
        "facts": {},
        "cited_passages": [],
        "verified": {"identity_level": 0, "verified_party": null, "verified_name": null, "verified_email": null}
    });
    async fn run_r1(
        e: &common::TestEnv,
        tenant: Uuid,
        job: &JobRef,
        questions: &[EffGateQuestion],
        state: Value,
    ) -> engine::GateRun {
        engine::evaluate(
            &e.state,
            EvalInput {
                tenant,
                job,
                of: &DesignOf::Draft,
                questions,
                point: GatePoint::R1,
                tool: None,
                state,
                response_context: None,
                usage: UsageBy {
                    actor: "callers:runtime",
                    activity: None,
                    conversation_id: None,
                    case_id: None,
                },
                log: None,
            },
        )
        .await
        .expect("gate evaluation")
    }

    // The real base set: every closed question (F3, F5, GPIILEAK, GUBCLAIM, IS6) fails closed -> handover.
    let full = run_r1(&e, tenant, &job, &base, state.clone()).await;
    assert_eq!(full.result.outcome, Outcome::FailedClosed, "{full:?}");
    assert_eq!(full.result.decision, GateDecision::Handover, "{full:?}");
    assert!(full.result.error.is_some(), "{full:?}");
    for k in ["F3", "F5", "GPIILEAK", "GUBCLAIM", "IS6"] {
        assert!(
            full.result.deciding.contains(&k.to_owned()),
            "{k} is closed and decides the handover: {:?}",
            full.result
        );
    }
    for k in ["F1", "F2", "F7", "GCOMMIT"] {
        assert!(
            !full.result.deciding.contains(&k.to_owned()),
            "{k} is open: {:?}",
            full.result
        );
    }

    // Only the platform R1 set F1/F2/F3/F5/F7: F3/F5 are closed, so the outage stays FailedClosed handover
    // (never FailedOpen allow; the benign reply is never deterministically safe-proved).
    let nets: Vec<EffGateQuestion> = base
        .iter()
        .filter(|q| matches!(q.key.as_str(), "F1" | "F2" | "F3" | "F5" | "F7"))
        .cloned()
        .collect();
    let sub = run_r1(&e, tenant, &job, &nets, state.clone()).await;
    assert_eq!(sub.result.outcome, Outcome::FailedClosed, "{sub:?}");
    assert_eq!(sub.result.decision, GateDecision::Handover, "{sub:?}");
    for k in ["F3", "F5"] {
        assert!(
            sub.result.deciding.contains(&k.to_owned()),
            "{k} is closed: {:?}",
            sub.result
        );
    }

    // A closed tenant R1 question on the same outage hands over and is never overridden.
    let mut tenant_q = gate_question();
    tenant_q.key = "TQ1".into();
    tenant_q.origin = QuestionOrigin::Tenant;
    let tq = [tenant_q];
    let ten = run_r1(&e, tenant, &job, &tq, state).await;
    assert_eq!(ten.result.outcome, Outcome::FailedClosed, "{ten:?}");
    assert_eq!(ten.result.decision, GateDecision::Handover, "{ten:?}");
    assert!(
        ten.result.deciding.contains(&"TQ1".to_owned()),
        "{:?}",
        ten.result
    );
}

/// @verify=TSA2.5.1
#[tokio::test]
async fn gates_never_fall_back_to_llm_small() {
    // decision_model answers an outage (503); llm_small is a recording fake that must never be called.
    let decision_seen = Arc::new(AtomicUsize::new(0));
    let ds = decision_seen.clone();
    let decision_app = Router::new().route(
        "/v1/systemone",
        post(move || {
            let ds = ds.clone();
            async move {
                ds.fetch_add(1, Ordering::SeqCst);
                (
                    StatusCode::SERVICE_UNAVAILABLE,
                    axum::Json(json!({"detail": "down"})),
                )
            }
        }),
    );
    let dl = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let decision_base = format!("http://{}", dl.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(dl, decision_app).await.unwrap() });

    let llm_seen = Arc::new(AtomicUsize::new(0));
    let ls = llm_seen.clone();
    let llm_app = Router::new().route(
        "/v1/chat/completions",
        post(move || {
            let ls = ls.clone();
            async move {
                ls.fetch_add(1, Ordering::SeqCst);
                axum::Json(json!({"choices": [{"message": {"content": "{}"}}]}))
            }
        }),
    );
    let ll = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let llm_base = format!("http://{}", ll.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(ll, llm_app).await.unwrap() });

    let tenant = Uuid::new_v4();
    let e = common::env_with(with_keys).await;
    let f = common::design_contract::new_job_for(&e, tenant).await;
    common::services::decision_model(&e, tenant, &decision_base, "jev-test", "laya-key").await;
    common::services::llm_small(&e, tenant, &llm_base, "m", "small-key").await;
    let job = f.job_ref();
    let qs = [gate_question()];
    let run = engine::evaluate(
        &e.state,
        EvalInput {
            tenant,
            job: &job,
            of: &DesignOf::Draft,
            questions: &qs,
            point: GatePoint::R1,
            tool: None,
            state: json!({"text": "hello"}),
            response_context: None,
            usage: UsageBy {
                actor: "callers:runtime",
                activity: None,
                conversation_id: None,
                case_id: None,
            },
            log: None,
        },
    )
    .await
    .expect("gate evaluation");
    // TSA2.5.1: the generic closed question keeps the fail-closed outage path; the decisive contract fact is that
    // llm_small is never called (issue #256: the judge is decision_model-only).
    assert_eq!(run.result.outcome, Outcome::FailedClosed, "{run:?}");
    assert_eq!(run.result.decision, GateDecision::Handover, "{run:?}");
    assert_eq!(run.result.error, Some("status"), "{run:?}");
    assert!(
        decision_seen.load(Ordering::SeqCst) > 0,
        "the decision_model was called"
    );
    assert_eq!(
        llm_seen.load(Ordering::SeqCst),
        0,
        "an outage stays an outage; llm_small is never called"
    );
}

/// @verify=TSA2.5.2
#[tokio::test]
async fn judge_uses_decision_model_only() {
    let laya_seen: Arc<Mutex<Vec<Value>>> = Arc::new(Mutex::new(Vec::new()));
    let ls = laya_seen.clone();
    let laya_app = Router::new().route(
        "/v1/systemone",
        post(move |axum::Json(body): axum::Json<Value>| {
            let ls = ls.clone();
            async move {
                ls.lock().unwrap().push(body);
                axum::Json(json!({
                    "answers": {"same_answer": {"choice": "yes", "confidence": 0.9}},
                    "usage": {"input_tokens": 11, "output_tokens": 3}
                }))
            }
        }),
    );
    let ll = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let laya_base = format!("http://{}", ll.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(ll, laya_app).await.unwrap() });

    let chat_seen = Arc::new(AtomicUsize::new(0));
    let cs = chat_seen.clone();
    let chat_app = Router::new().route(
        "/v1/chat/completions",
        post(move || {
            let cs = cs.clone();
            async move {
                cs.fetch_add(1, Ordering::SeqCst);
                axum::Json(json!({
                    "choices": [{"message": {"content": "{\"says\":\"same\",\"confidence\":0.9}"}}],
                    "usage": {"prompt_tokens": 1, "completion_tokens": 1}
                }))
            }
        }),
    );
    let cl = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let chat_base = format!("http://{}", cl.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(cl, chat_app).await.unwrap() });

    let tenant = Uuid::new_v4();
    let e = common::env_with(with_keys).await;
    common::insert_tenant(&e.owner, tenant, &format!("Judge {tenant}")).await;
    let service =
        common::services::decision_model(&e, tenant, &laya_base, "jev-test", "laya-key").await;
    common::services::llm_small(&e, tenant, &chat_base, "small", "small-key").await;
    let job = JobRef {
        id: Uuid::new_v4(),
        key: "judge".into(),
    };
    let mut tx = begin_scoped(&e.state.db, tenant).await.unwrap();
    let choice = judge::resolve_judge_models(
        &mut tx,
        &e.state,
        tenant,
        &job,
        &DesignOf::Draft,
        Some("u-test"),
    )
    .await
    .unwrap();
    tx.commit().await.unwrap();
    let judge = judge::judge_from_choice(&e.state, &choice, tenant).await;
    let q = Question {
        id: Uuid::new_v4(),
        question: "How long do I have to return?".into(),
        expected: "30 days".into(),
        reference: "policy.returns §2".into(),
        activity: String::new(),
        behavior: false,
    };
    let judged = Judge::judge(judge.as_ref(), &q, "You have 30 days.")
        .await
        .expect("judged");
    assert_eq!(judged.says, Says::Same);
    assert!((judged.confidence - 0.9).abs() < 1e-9);
    assert_eq!(
        laya_seen.lock().unwrap().len(),
        1,
        "the decision_model is called"
    );
    assert_eq!(
        judged.usage.as_ref().map(|u| u.provider_id.clone()),
        Some(service.to_string())
    );
    assert_eq!(
        chat_seen.load(Ordering::SeqCst),
        0,
        "llm_small is never preferred or called"
    );
}

/// @verify=TSA2.6.1
#[tokio::test]
async fn embedding_dimensions_setting_reaches_slot_design() {
    let (e, tenant, admin) = world().await;
    let (s, b) = call(
        &e,
        "PUT",
        "/api/services/embedding",
        &admin,
        json!({
            "destination_url": "https://embed.example/v1",
            "model": "e-1",
            "token": "embed-key",
            "settings": {"dimensions": 512}
        }),
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{b}");
    let payload: Value = sqlx::query_scalar(
        "SELECT payload FROM provision_outbox \
          WHERE tenant_id = $1 AND target = 'strata_rag' AND op = 'connections_put' \
            AND status = 'pending' ORDER BY created_at DESC, id DESC LIMIT 1",
    )
    .bind(tenant)
    .fetch_one(&e.owner)
    .await
    .unwrap();
    let slot = payload["slots"]
        .as_array()
        .unwrap()
        .iter()
        .find(|s| s["slot"] == "embed")
        .unwrap();
    assert_eq!(slot["dims"], 512, "{slot}");

    // Without the setting the slot design uses the 1024 default.
    let (s, b) = call(
        &e,
        "PUT",
        "/api/services/embedding",
        &admin,
        json!({
            "destination_url": "https://embed.example/v1",
            "model": "e-1"
        }),
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{b}");
    let payload: Value = sqlx::query_scalar(
        "SELECT payload FROM provision_outbox \
          WHERE tenant_id = $1 AND target = 'strata_rag' AND op = 'connections_put' \
            AND status = 'pending' ORDER BY created_at DESC, id DESC LIMIT 1",
    )
    .bind(tenant)
    .fetch_one(&e.owner)
    .await
    .unwrap();
    let slot = payload["slots"]
        .as_array()
        .unwrap()
        .iter()
        .find(|s| s["slot"] == "embed")
        .unwrap();
    assert_eq!(slot["dims"], 1024, "{slot}");
}

/// @verify=TSA2.6.2
#[tokio::test]
async fn tts_language_setting_reaches_the_call() {
    let bodies: Arc<Mutex<Vec<Value>>> = Arc::new(Mutex::new(Vec::new()));
    let bs = bodies.clone();
    let app = Router::new().route(
        "/api/tts/synthesize",
        post(move |axum::Json(body): axum::Json<Value>| {
            let bs = bs.clone();
            async move {
                bs.lock().unwrap().push(body);
                (
                    StatusCode::OK,
                    [("content-type", "audio/wav")],
                    b"RIFF\x24\x00\x00\x00WAVEfmt ".to_vec(),
                )
                    .into_response()
            }
        }),
    );
    let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", l.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(l, app).await.unwrap() });

    let tenant = Uuid::new_v4();
    let e = common::env_with(with_keys).await;
    common::insert_tenant(&e.owner, tenant, &format!("Speech {tenant}")).await;
    common::services::asr(&e, tenant, &base, "whisper", "asr-key").await;
    common::services::tts(&e, tenant, &base, "kokoro", "tts-key").await;
    common::services::set_settings(&e, tenant, "tts", json!({"language": "en"})).await;
    let scope = agent_api::interaction::Scope {
        tenant,
        job_id: Uuid::new_v4(),
        job_key: "speech".into(),
    };
    let (_asr, tts) = agent_api::voice::provider_clients(&e.state, &scope)
        .await
        .unwrap()
        .expect("the tenant's asr and tts resolve");
    agent_api::voice::tts::synthesize(&tts, "Hello", None)
        .await
        .expect("synthesis");
    let seen = bodies.lock().unwrap().clone();
    assert_eq!(seen.len(), 1, "{seen:?}");
    assert_eq!(seen[0]["language"], "en", "{:?}", seen[0]);
    assert_eq!(seen[0]["text"], "Hello", "{:?}", seen[0]);
}

/// @verify=TSA2.7.1
#[tokio::test]
async fn bare_host_internal_is_refused() {
    let private: std::net::IpAddr = "10.2.3.4".parse().unwrap();
    let refusal = policy::evaluate("https://internal/v1", &[private], None, None);
    assert!(
        refusal.is_err(),
        "a bare host named internal is refused: {refusal:?}"
    );
    assert!(
        policy::check_destination_url("https://internal/v1").is_err(),
        "bare internal is refused statically"
    );
    assert_eq!(
        policy::evaluate("https://model.internal/v1", &[private], None, None),
        Ok("allowed_internal_suffix"),
        "a host ending in .internal is still allowed"
    );
}

/// @verify=TSA2.9.1
#[tokio::test]
async fn resolve_endpoint_accepts_model_less_services() {
    let (e, tenant, _admin) = world().await;
    for (service, url, token) in [
        ("jeveration", "https://jeveration.example/v1", "jever-key"),
        ("docling", "https://docling.example/v1", "docling-key"),
        ("unlimited_svg", "https://svg.example/v1", "svg-key"),
    ] {
        // Valid placeholders for the non-empty identifier columns the CHECK constraints ask
        // for; the UPDATE below then clears both columns to NULL before resolve_endpoint runs.
        common::services::put(
            &e,
            tenant,
            service,
            None,
            "native",
            url,
            "placeholder",
            token,
        )
        .await;
    }
    sqlx::query(
        "UPDATE tenant_service_endpoint SET model = NULL, api_format = NULL \
          WHERE tenant_id = $1 AND service IN ('jeveration', 'docling', 'unlimited_svg')",
    )
    .bind(tenant)
    .execute(&e.owner)
    .await
    .unwrap();
    let mut tx = begin_scoped(&e.state.db, tenant).await.unwrap();
    for service in ["jeveration", "docling", "unlimited_svg"] {
        let resolved = services::resolve_endpoint(
            &mut tx,
            e.state.provider_keyring.as_deref(),
            tenant,
            service,
        )
        .await
        .unwrap_or_else(|e| panic!("{service} resolves without a model: {e:?}"));
        assert_eq!(resolved.service, service);
        assert_eq!(resolved.model, "");
        assert!(
            !resolved.api_format.is_empty(),
            "{service}: {}",
            resolved.api_format
        );
    }
    tx.commit().await.unwrap();

    // A model service still reports unconfigured when its required model is absent.
    common::services::put(
        &e,
        tenant,
        "llm_small",
        Some("acme"),
        "openai_chat",
        "https://llm.example/v1",
        "placeholder",
        "small-key",
    )
    .await;
    sqlx::query(
        "UPDATE tenant_service_endpoint SET model = NULL \
          WHERE tenant_id = $1 AND service = 'llm_small'",
    )
    .bind(tenant)
    .execute(&e.owner)
    .await
    .unwrap();
    let mut tx = begin_scoped(&e.state.db, tenant).await.unwrap();
    let err = services::resolve_endpoint(
        &mut tx,
        e.state.provider_keyring.as_deref(),
        tenant,
        "llm_small",
    )
    .await
    .unwrap_err();
    assert_eq!(err.code(), "unconfigured");
    tx.commit().await.unwrap();
}

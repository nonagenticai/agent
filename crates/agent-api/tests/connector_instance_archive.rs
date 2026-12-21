//! 0298 — connector-instance archive: `POST /api/connections/systems/{id}/archive` and the read filters.
//! Covered: role guard (integrations_manager, tenant_admin implied), confirm key, missing/already archived 404,
//! platform-managed 409, in-use refusals (working route, mapping override, current/approved release snapshot route
//! and mapping; `applied_earlier` and `withdrawn` releases are ignored), rollback/apply to a release whose snapshot
//! names an archived system refused 409 `release_instance_archived`, list hiding / `include_archived`, every `{id}`
//! route 404, credential +
//! sample wipe with contract history kept, OAuth state consumption and archived callback, terminal trigger guard,
//! tenant-template pin/usage/recorded-response exclusion and retire unblock, cross-tenant pin read, audit vocab,
//! and tenant erasure of an archived instance.
use crate::b5::support as b5_support;
use crate::common;

use std::collections::HashMap;

use agent_api::connectors::oauth;
use agent_api::connectors::tenant_templates;
use agent_api::design::DraftRef;
use agent_api::error::ApiError;
use agent_api::platform_db::begin_platform;
use agent_api::tenancy::begin_scoped;
use axum::http::StatusCode;
use base64::Engine as _;
use common::design_contract::{self, ContractJob};
use common::platform::{Op, generic_rest, publish_template};
use common::{TestEnv, get, insert_tenant, insert_user, json, person, send, sqlstate};
use http_body_util::BodyExt;
use serde_json::{Value, json};
use tower::ServiceExt;
use uuid::Uuid;

fn with_keys(vars: &mut HashMap<String, String>) {
    let key = base64::engine::general_purpose::STANDARD.encode([9u8; 32]);
    vars.insert(
        "TENANT_DATA_KEYS".to_string(),
        format!(r#"{{"k1":"{key}"}}"#),
    );
    vars.insert("TENANT_DATA_KEY_CURRENT".to_string(), "k1".to_string());
}

struct World {
    e: TestEnv,
    t: Uuid,
    admin: String,
    im: String,
    obs: String,
}

async fn world() -> World {
    let e = common::env_with(with_keys).await;
    publish_template(
        &e,
        "test_shop",
        "3",
        &[Op::star("order", "read"), Op::star("order", "list")],
    )
    .await
    .unwrap();
    let t = Uuid::new_v4();
    insert_tenant(&e.owner, t, "Archive Co").await;
    insert_user(&e.owner, "u-admin", t, "tenant_admin").await;
    insert_user(&e.owner, "u-im", t, "integrations_manager").await;
    insert_user(&e.owner, "u-obs", t, "tenant_user").await;
    World {
        e,
        t,
        admin: person("u-admin", &[]),
        im: person("u-im", &[]),
        obs: person("u-obs", &[]),
    }
}

fn code(b: &Value) -> &str {
    b["error"]["code"].as_str().unwrap_or("")
}

async fn call(w: &World, tok: &str, method: &str, uri: &str, body: Value) -> (StatusCode, Value) {
    send(&w.e.app, json(method, uri, Some(tok), body)).await
}

async fn create_instance(w: &World, id: &str) -> Value {
    let (s, b) = call(
        w,
        &w.im,
        "POST",
        "/api/connections/systems",
        json!({
            "id": id, "label": format!("Shop {id}"), "template_key": "test_shop",
            "template_version": "3", "env": "test", "base_url": "", "env_ids": {},
            "max_rps": null, "stub": true
        }),
    )
    .await;
    assert_eq!(s, StatusCode::CREATED, "{b}");
    b
}

async fn archive(w: &World, tok: &str, id: &str, confirm: &str) -> (StatusCode, Value) {
    call(
        w,
        tok,
        "POST",
        &format!("/api/connections/systems/{id}/archive"),
        json!({"confirm_key": confirm}),
    )
    .await
}

async fn audit_details(w: &World, action: &str) -> Value {
    sqlx::query_scalar("SELECT details FROM audit_event WHERE tenant_id = $1 AND action = $2 ORDER BY id DESC LIMIT 1")
        .bind(w.t)
        .bind(action)
        .fetch_one(&w.e.owner)
        .await
        .unwrap()
}

async fn insert_job(w: &World, key: &str) -> Uuid {
    sqlx::query_scalar(
        "INSERT INTO jobs (tenant_id, key, label, pins, created_by) \
         VALUES ($1, $2, $2, '[]', 'test') RETURNING id",
    )
    .bind(w.t)
    .bind(key)
    .fetch_one(&w.e.owner)
    .await
    .unwrap()
}

/// A `job_release` row of `state` (`approved`/`current`/`applied_earlier`/`withdrawn`) with an empty bundle; returns
/// nothing.
async fn insert_release(w: &World, job: Uuid, release_id: &str, state: &str) {
    let sha = |c: char| format!("sha256:{}", c.to_string().repeat(64));
    // `job_release_state_released_check`: current/applied_earlier rows carry released_by + released_at
    let released = matches!(state, "current" | "applied_earlier");
    sqlx::query(
        "INSERT INTO job_release (tenant_id, job_id, release_id, hash, bundle_hash, bundle, selection, pins, \
                provenance, requires, causes, state, approved_by, approved_at, snapshot_kinds, released_by, \
                released_at) \
         VALUES ($1, $2, $3, $4, $5, '{}', '{}', '[]', '{}', '{}', '{}', $6, 'u-rm', now(), \
                 ARRAY['route', 'mapping_override'], \
                 CASE WHEN $7 THEN 'u-rm' ELSE NULL END, CASE WHEN $7 THEN now() ELSE NULL END)",
    )
    .bind(w.t)
    .bind(job)
    .bind(release_id)
    .bind(sha('a'))
    .bind(sha('b'))
    .bind(state)
    .bind(released)
    .execute(&w.e.owner)
    .await
    .unwrap();
}

async fn insert_route_snapshot(w: &World, job: Uuid, release_id: &str, instance: &str) {
    sqlx::query(
        "INSERT INTO release_snapshot (tenant_id, job_id, release_id, key, kind, ref, snap) \
         VALUES ($1, $2, $3, 'route:order.read:prod', 'route', $4, $5)",
    )
    .bind(w.t)
    .bind(job)
    .bind(release_id)
    .bind(json!({"object": "order", "verb": "read", "variant": "*", "env": "prod"}))
    .bind(json!({"v": {
        "object": "order", "verb": "read", "variant": "*", "env": "prod",
        "target": {"kind": "instance", "instance_id": instance},
        "updated_by": "test", "updated_at": "2026-12-21T00:00:00Z"
    }}))
    .execute(&w.e.owner)
    .await
    .unwrap();
}

async fn insert_mapping_snapshot(w: &World, job: Uuid, release_id: &str, instance: &str) {
    sqlx::query(
        "INSERT INTO release_snapshot (tenant_id, job_id, release_id, key, kind, ref, snap) \
         VALUES ($1, $2, $3, $4, 'mapping_override', $5, $6)",
    )
    .bind(w.t)
    .bind(job)
    .bind(release_id)
    .bind(format!("mapping:{instance}:order.read:status"))
    .bind(json!({"instance": instance, "op": "order.read", "field": "status"}))
    .bind(json!({"v": {
        "op": "order.read", "field": "status", "default_path": "$.x", "path": "$.y",
        "updated_by": "test", "updated_at": "2026-12-21T00:00:00Z"
    }}))
    .execute(&w.e.owner)
    .await
    .unwrap();
}

async fn insert_oauth_state(w: &World, instance: &str, token: &str, consumed: bool) {
    sqlx::query(
        "INSERT INTO connector_oauth_state (tenant_id, instance_id, state_hash, redirect_uri, \
                code_verifier_ciphertext, code_verifier_nonce, dek_version, code_verifier_fingerprint, \
                expires_at, consumed_at) \
         VALUES ($1, $2, $3, 'https://agent.example/api/connectors/oauth/callback', $4, $5, 1, 'fp', \
                 now() + interval '10 minutes', CASE WHEN $6 THEN now() ELSE NULL END)",
    )
    .bind(w.t)
    .bind(instance)
    .bind(oauth::state_hash(token))
    .bind(vec![1u8; 16])
    .bind(vec![2u8; 12])
    .bind(consumed)
    .execute(&w.e.owner)
    .await
    .unwrap();
}

#[tokio::test]
async fn archive_permissions_confirm_and_refusals() {
    let w = world().await;
    create_instance(&w, "sys-a").await;

    // observer is 403, missing role named
    let (s, b) = archive(&w, &w.obs, "sys-a", "sys-a").await;
    assert_eq!(
        (s, b["error"]["missing_role"].as_str()),
        (StatusCode::FORBIDDEN, Some("integrations_manager")),
        "{b}"
    );
    // wrong confirm is 422 and leaves the row live
    let (s, b) = archive(&w, &w.admin, "sys-a", "wrong").await;
    assert_eq!(s, StatusCode::UNPROCESSABLE_ENTITY, "{b}");
    assert_eq!(code(&b), "confirm_key_mismatch");
    let (s, _) = send(&w.e.app, get("/api/connections/systems/sys-a", Some(&w.im))).await;
    assert_eq!(s, StatusCode::OK);
    // extra body field is refused (deny_unknown_fields)
    let (s, b) = call(
        &w,
        &w.im,
        "POST",
        "/api/connections/systems/sys-a/archive",
        json!({"confirm_key": "sys-a", "extra": true}),
    )
    .await;
    assert_eq!(s, StatusCode::BAD_REQUEST, "{b}");
    assert_eq!(code(&b), "invalid_body");
    // missing id is 404
    let (s, b) = archive(&w, &w.im, "no-such-sys", "no-such-sys").await;
    assert_eq!(
        (s, code(&b)),
        (StatusCode::NOT_FOUND, "instance_not_found"),
        "{b}"
    );
    // another tenant cannot see or archive it
    let other = Uuid::new_v4();
    insert_tenant(&w.e.owner, other, "Other Co").await;
    insert_user(&w.e.owner, "u-other-im", other, "integrations_manager").await;
    let (s, b) = archive(&w, &person("u-other-im", &[]), "sys-a", "sys-a").await;
    assert_eq!(
        (s, code(&b)),
        (StatusCode::NOT_FOUND, "instance_not_found"),
        "{b}"
    );

    // integrations_manager archives; the response carries archived_at; the credential is gone from the JSON
    let (s, b) = archive(&w, &w.im, "sys-a", "sys-a").await;
    assert_eq!(s, StatusCode::OK, "{b}");
    assert_eq!(b["id"], "sys-a");
    assert!(b["archived_at"].is_string(), "{b}");
    assert_eq!(b["credential"]["set"], false);
    // terminal: a second archive is 404
    let (s, b) = archive(&w, &w.admin, "sys-a", "sys-a").await;
    assert_eq!(
        (s, code(&b)),
        (StatusCode::NOT_FOUND, "instance_not_found"),
        "{b}"
    );

    // tenant_admin (implied role) archives too
    create_instance(&w, "sys-b").await;
    let (s, b) = archive(&w, &w.admin, "sys-b", "sys-b").await;
    assert_eq!(s, StatusCode::OK, "{b}");
    assert!(b["archived_at"].is_string(), "{b}");

    // a platform-connector instance is 409 platform_managed
    sqlx::query(
        "INSERT INTO connector_instance (tenant_id, id, label, template_scope, template_key, \
                template_version, env, base_url, stub, platform, status, created_by) \
         VALUES ($1, 'platform-sys', 'Platform', 'platform', 'test_shop', '3', 'all', '', false, true, \
                 'ok', 'test')",
    )
    .bind(w.t)
    .execute(&w.e.owner)
    .await
    .unwrap();
    let (s, b) = archive(&w, &w.admin, "platform-sys", "platform-sys").await;
    assert_eq!(
        (s, code(&b)),
        (StatusCode::CONFLICT, "platform_managed"),
        "{b}"
    );
}

#[tokio::test]
async fn archive_hides_the_system_and_every_read_or_mutation_is_404() {
    let w = world().await;
    create_instance(&w, "sys-hide").await;
    // visible by default, with archived_at null
    let (s, b) = send(&w.e.app, get("/api/connections/systems", Some(&w.obs))).await;
    assert_eq!(s, StatusCode::OK, "{b}");
    assert_eq!(b["items"].as_array().unwrap().len(), 1);
    assert!(b["items"][0]["archived_at"].is_null(), "{b}");
    // include_archived=true is accepted
    let (s, b) = send(
        &w.e.app,
        get(
            "/api/connections/systems?include_archived=true",
            Some(&w.obs),
        ),
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{b}");
    assert_eq!(b["items"].as_array().unwrap().len(), 1);
    let (s, b) = send(
        &w.e.app,
        get(
            "/api/connections/systems?include_archived=maybe",
            Some(&w.obs),
        ),
    )
    .await;
    assert_eq!(s, StatusCode::UNPROCESSABLE_ENTITY, "{b}");
    assert_eq!(code(&b), "invalid_query");

    // cross-tenant pin read sees the platform-scope instance only while live
    let mut tx = begin_platform(&w.e.state.db).await.unwrap();
    let pins: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM agent_connector_pins() WHERE tenant_id = $1 AND instance_id = 'sys-hide'",
    )
    .bind(w.t)
    .fetch_one(&mut *tx)
    .await
    .unwrap();
    tx.commit().await.unwrap();
    assert_eq!(pins, 1);

    let (s, b) = archive(&w, &w.im, "sys-hide", "sys-hide").await;
    assert_eq!(s, StatusCode::OK, "{b}");

    // hidden from the default list, present with the flag and an archived_at timestamp
    let (s, b) = send(&w.e.app, get("/api/connections/systems", Some(&w.obs))).await;
    assert_eq!(s, StatusCode::OK, "{b}");
    assert_eq!(b["items"], json!([]), "{b}");
    let (s, b) = send(
        &w.e.app,
        get(
            "/api/connections/systems?include_archived=true",
            Some(&w.obs),
        ),
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{b}");
    assert_eq!(b["items"].as_array().unwrap().len(), 1, "{b}");
    assert_eq!(b["items"][0]["id"], "sys-hide");
    assert!(b["items"][0]["archived_at"].is_string(), "{b}");

    // cross-tenant pins no longer list it
    let mut tx = begin_platform(&w.e.state.db).await.unwrap();
    let pins: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM agent_connector_pins() WHERE tenant_id = $1 AND instance_id = 'sys-hide'",
    )
    .bind(w.t)
    .fetch_one(&mut *tx)
    .await
    .unwrap();
    tx.commit().await.unwrap();
    assert_eq!(pins, 0);

    // detail and every mutation route is 404 instance_not_found
    let (s, b) = send(
        &w.e.app,
        get("/api/connections/systems/sys-hide/insight", Some(&w.obs)),
    )
    .await;
    assert_eq!(
        (s, code(&b)),
        (StatusCode::NOT_FOUND, "instance_not_found"),
        "{b}"
    );
    for (method, uri, body) in [
        (
            "GET",
            "/api/connections/systems/sys-hide".to_owned(),
            Value::Null,
        ),
        (
            "PATCH",
            "/api/connections/systems/sys-hide".to_owned(),
            json!({"label": "x"}),
        ),
        (
            "PUT",
            "/api/connections/systems/sys-hide/credential".to_owned(),
            json!({"service_token": "x"}),
        ),
        (
            "POST",
            "/api/connections/systems/sys-hide/repin".to_owned(),
            json!({"version": "4"}),
        ),
        (
            "POST",
            "/api/connections/systems/sys-hide/contract-tests".to_owned(),
            json!({"op": "order.read"}),
        ),
        (
            "POST",
            "/api/connections/systems/sys-hide/samples".to_owned(),
            json!({"op": "order.read"}),
        ),
        (
            "PUT",
            "/api/connections/systems/sys-hide/mappings/order.read/status".to_owned(),
            json!({"path": "$.x"}),
        ),
        (
            "DELETE",
            "/api/connections/systems/sys-hide/mappings/order.read/status".to_owned(),
            Value::Null,
        ),
        (
            "POST",
            "/api/connections/systems/sys-hide/oauth/start".to_owned(),
            Value::Null,
        ),
        (
            "POST",
            "/api/connections/systems/sys-hide/archive".to_owned(),
            json!({"confirm_key": "sys-hide"}),
        ),
    ] {
        let (s, b) = if method == "GET" {
            send(&w.e.app, get(&uri, Some(&w.im))).await
        } else {
            call(&w, &w.im, method, &uri, body).await
        };
        assert_eq!(
            (s, code(&b)),
            (StatusCode::NOT_FOUND, "instance_not_found"),
            "{method} {uri}: {b}"
        );
    }

    // the archived id stays taken (permanent identity)
    let (s, b) = call(
        &w,
        &w.im,
        "POST",
        "/api/connections/systems",
        json!({
            "id": "sys-hide", "label": "Again", "template_key": "test_shop",
            "template_version": "3", "env": "test", "base_url": "", "env_ids": {},
            "max_rps": null, "stub": true
        }),
    )
    .await;
    assert_eq!(
        (s, code(&b)),
        (StatusCode::CONFLICT, "instance_exists"),
        "{b}"
    );
}

#[tokio::test]
async fn archive_refuses_while_referenced_except_withdrawn_release() {
    let w = world().await;
    // working route (any job/env) blocks the archive
    let job = insert_job(&w, "job_one").await;
    create_instance(&w, "ref-route").await;
    sqlx::query(
        "INSERT INTO operation_route (tenant_id, job_id, object, verb, variant, env, target_kind, \
                instance_id, updated_by) \
         VALUES ($1, $2, 'order', 'read', '*', 'test', 'instance', 'ref-route', 'test')",
    )
    .bind(w.t)
    .bind(job)
    .execute(&w.e.owner)
    .await
    .unwrap();
    let (s, b) = archive(&w, &w.im, "ref-route", "ref-route").await;
    assert_eq!(
        (s, code(&b)),
        (StatusCode::CONFLICT, "instance_in_use"),
        "{b}"
    );
    assert_eq!(b["error"]["routes"], 1, "{b}");
    sqlx::query("DELETE FROM operation_route WHERE instance_id = 'ref-route'")
        .execute(&w.e.owner)
        .await
        .unwrap();
    let (s, b) = archive(&w, &w.im, "ref-route", "ref-route").await;
    assert_eq!(s, StatusCode::OK, "{b}");

    // working mapping override blocks the archive
    create_instance(&w, "ref-override").await;
    sqlx::query(
        "INSERT INTO field_mapping_override (tenant_id, instance_id, op, field, default_path, path, updated_by) \
         VALUES ($1, 'ref-override', 'order.read', 'status', '$.a', '$.b', 'test')",
    )
    .bind(w.t)
    .execute(&w.e.owner)
    .await
    .unwrap();
    let (s, b) = archive(&w, &w.im, "ref-override", "ref-override").await;
    assert_eq!(
        (s, code(&b)),
        (StatusCode::CONFLICT, "instance_in_use"),
        "{b}"
    );
    assert_eq!(b["error"]["overrides"], 1, "{b}");
    sqlx::query("DELETE FROM field_mapping_override WHERE instance_id = 'ref-override'")
        .execute(&w.e.owner)
        .await
        .unwrap();
    let (s, b) = archive(&w, &w.im, "ref-override", "ref-override").await;
    assert_eq!(s, StatusCode::OK, "{b}");

    // a withdrawn release snapshot is ignored
    let job_rel = insert_job(&w, "job_rel").await;
    create_instance(&w, "ref-withdrawn").await;
    insert_release(&w, job_rel, "cfg-2026-12-21.1", "withdrawn").await;
    insert_route_snapshot(&w, job_rel, "cfg-2026-12-21.1", "ref-withdrawn").await;
    let (s, b) = archive(&w, &w.im, "ref-withdrawn", "ref-withdrawn").await;
    assert_eq!(s, StatusCode::OK, "{b}");

    // an approved release snapshot route blocks
    create_instance(&w, "ref-release").await;
    insert_release(&w, job_rel, "cfg-2026-12-21.2", "approved").await;
    insert_route_snapshot(&w, job_rel, "cfg-2026-12-21.2", "ref-release").await;
    let (s, b) = archive(&w, &w.im, "ref-release", "ref-release").await;
    assert_eq!(
        (s, code(&b)),
        (StatusCode::CONFLICT, "instance_in_use"),
        "{b}"
    );
    assert_eq!(b["error"]["releases"], 1, "{b}");

    // a current release snapshot route blocks too
    create_instance(&w, "ref-current").await;
    insert_release(&w, job_rel, "cfg-2026-12-21.4", "current").await;
    insert_route_snapshot(&w, job_rel, "cfg-2026-12-21.4", "ref-current").await;
    let (s, b) = archive(&w, &w.im, "ref-current", "ref-current").await;
    assert_eq!(
        (s, code(&b)),
        (StatusCode::CONFLICT, "instance_in_use"),
        "{b}"
    );
    assert_eq!(b["error"]["releases"], 1, "{b}");

    // an approved release snapshot mapping override blocks
    create_instance(&w, "ref-map-release").await;
    insert_release(&w, job_rel, "cfg-2026-12-21.3", "approved").await;
    insert_mapping_snapshot(&w, job_rel, "cfg-2026-12-21.3", "ref-map-release").await;
    let (s, b) = archive(&w, &w.im, "ref-map-release", "ref-map-release").await;
    assert_eq!(
        (s, code(&b)),
        (StatusCode::CONFLICT, "instance_in_use"),
        "{b}"
    );
    assert_eq!(b["error"]["releases"], 1, "{b}");

    // an applied_earlier release snapshot is history and does not block the archive
    create_instance(&w, "ref-earlier").await;
    insert_release(&w, job_rel, "cfg-2026-12-21.5", "applied_earlier").await;
    insert_route_snapshot(&w, job_rel, "cfg-2026-12-21.5", "ref-earlier").await;
    let (s, b) = archive(&w, &w.im, "ref-earlier", "ref-earlier").await;
    assert_eq!(s, StatusCode::OK, "{b}");
    assert!(b["archived_at"].is_string(), "{b}");

    // an applied_earlier mapping override snapshot is ignored too
    create_instance(&w, "ref-map-earlier").await;
    insert_release(&w, job_rel, "cfg-2026-12-21.6", "applied_earlier").await;
    insert_mapping_snapshot(&w, job_rel, "cfg-2026-12-21.6", "ref-map-earlier").await;
    let (s, b) = archive(&w, &w.im, "ref-map-earlier", "ref-map-earlier").await;
    assert_eq!(s, StatusCode::OK, "{b}");
    assert!(b["archived_at"].is_string(), "{b}");
}

async fn release_state(e: &TestEnv, f: &ContractJob, id: &str) -> String {
    sqlx::query_scalar("SELECT state FROM job_release WHERE job_id = $1 AND release_id = $2")
        .bind(f.job.job_id)
        .bind(id)
        .fetch_one(&e.owner)
        .await
        .unwrap()
}

/// Rolling back/away to a release whose snapshot routes to a system that was archived afterwards is refused cleanly
/// (409 `release_instance_archived`), never resurrecting a route to a dead system; the archive itself is allowed
/// once the only reference is a historical `applied_earlier` release.
#[tokio::test]
async fn rollback_to_release_with_archived_instance_is_refused() {
    let w = world().await;
    let e = &w.e;
    // a fresh contract job in its own tenant (cuttable selection, routable required ops, knowledge bound)
    let f = b5_support::new_job(e).await;
    insert_user(&e.owner, "u-arch-im", f.tenant, "integrations_manager").await;
    let im = person("u-arch-im", &[]);
    let tok = design_contract::release_manager(e, &f).await;

    // a tenant system on the test env
    let (s, b) = call(
        &w,
        &im,
        "POST",
        "/api/connections/systems",
        json!({
            "id": "arch-sys", "label": "Archive Sys", "template_key": "test_shop",
            "template_version": "3", "env": "test", "base_url": "", "env_ids": {},
            "max_rps": null, "stub": true
        }),
    )
    .await;
    assert_eq!(s, StatusCode::CREATED, "{b}");

    // R1 routes order.read (test) to that system; cut and apply it
    design_contract::write(
        e,
        &f,
        "selection",
        &DraftRef::new(),
        Some(design_contract::cuttable_selection()),
    )
    .await;
    sqlx::query(
        "INSERT INTO operation_route (tenant_id, job_id, object, verb, variant, env, target_kind, \
                instance_id, updated_by) \
         VALUES ($1, $2, 'order', 'read', '*', 'test', 'instance', 'arch-sys', 'test')",
    )
    .bind(f.tenant)
    .bind(f.job.job_id)
    .execute(&e.owner)
    .await
    .unwrap();
    let r1 = design_contract::cut(e, &f, &tok, true).await;

    // the route leaves the draft; R2 is cut and applied, so R1 is history (applied_earlier)
    sqlx::query(
        "DELETE FROM operation_route WHERE tenant_id = $1 AND job_id = $2 \
            AND object = 'order' AND verb = 'read' AND variant = '*' AND env = 'test'",
    )
    .bind(f.tenant)
    .bind(f.job.job_id)
    .execute(&e.owner)
    .await
    .unwrap();
    let r2 = design_contract::cut(e, &f, &tok, true).await;
    assert_eq!(release_state(e, &f, &r1).await, "applied_earlier");
    assert_eq!(release_state(e, &f, &r2).await, "current");

    // archiving succeeds: R1's reference is history, R2 does not name the system
    let (s, b) = archive(&w, &im, "arch-sys", "arch-sys").await;
    assert_eq!(s, StatusCode::OK, "{b}");
    assert!(b["archived_at"].is_string(), "{b}");

    // rollback to R1 is refused cleanly with the explicit code, before anything moves
    let path = format!("/api/jobs/{}/releases/{r1}/apply", f.job.job_key);
    let (s, b) = send(&e.app, json("POST", &path, Some(&tok), json!({}))).await;
    assert_eq!(
        (s, code(&b)),
        (StatusCode::CONFLICT, "release_instance_archived"),
        "{b}"
    );
    assert_eq!(b["error"]["instances"], json!(["arch-sys"]), "{b}");
    assert!(
        b["error"]["message"]
            .as_str()
            .unwrap_or("")
            .contains("arch-sys"),
        "{b}"
    );
    let preview = format!("/api/jobs/{}/releases/{r1}/rollback-preview", f.job.job_key);
    let (s, b) = send(&e.app, get(&preview, Some(&tok))).await;
    assert_eq!(
        (s, code(&b)),
        (StatusCode::CONFLICT, "release_instance_archived"),
        "{b}"
    );
    assert_eq!(b["error"]["instances"], json!(["arch-sys"]), "{b}");

    // nothing moved: R2 is still current, R1 still history, no working route back to the archived system
    assert_eq!(release_state(e, &f, &r2).await, "current");
    assert_eq!(release_state(e, &f, &r1).await, "applied_earlier");
    let revived: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM operation_route WHERE job_id = $1 AND target_kind = 'instance' \
            AND instance_id = 'arch-sys'",
    )
    .bind(f.job.job_id)
    .fetch_one(&e.owner)
    .await
    .unwrap();
    assert_eq!(revived, 0);
}

#[tokio::test]
async fn archive_wipes_credential_and_sample_keeps_history_and_audits() {
    let w = world().await;
    // a non-stub system: only a real system holds a credential (a stub answers 409 `not_applicable`)
    let (s, b) = call(
        &w,
        &w.im,
        "POST",
        "/api/connections/systems",
        json!({
            "id": "sys-wipe", "label": "Shop sys-wipe", "template_key": "test_shop",
            "template_version": "3", "env": "test", "base_url": "https://shop.example.com",
            "env_ids": {}, "max_rps": null, "stub": false
        }),
    )
    .await;
    assert_eq!(s, StatusCode::CREATED, "{b}");
    let secret = "svc-secret-never-audited-949";
    let (s, b) = call(
        &w,
        &w.im,
        "PUT",
        "/api/connections/systems/sys-wipe/credential",
        json!({"service_token": secret}),
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{b}");
    sqlx::query(
        "INSERT INTO connector_sample (tenant_id, instance_id, op, body) \
         VALUES ($1, 'sys-wipe', 'order.read', '{\"sample\": true}')",
    )
    .bind(w.t)
    .execute(&w.e.owner)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO connector_contract_result (tenant_id, instance_id, op, env, side_effect, outcome, response) \
         VALUES ($1, 'sys-wipe', 'order.read', 'test', 'R', 'green', '{\"ok\": true}')",
    )
    .bind(w.t)
    .execute(&w.e.owner)
    .await
    .unwrap();
    insert_oauth_state(&w, "sys-wipe", "pending-state", false).await;
    insert_oauth_state(&w, "sys-wipe", "used-state", true).await;

    let (s, b) = archive(&w, &w.im, "sys-wipe", "sys-wipe").await;
    assert_eq!(s, StatusCode::OK, "{b}");
    assert_eq!(b["credential"]["set"], false, "{b}");
    assert!(b["sample"].is_null(), "{b}");
    assert_eq!(b["contract"].as_array().unwrap().len(), 1, "{b}");

    let creds: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM connector_credential WHERE instance_id = 'sys-wipe'",
    )
    .fetch_one(&w.e.owner)
    .await
    .unwrap();
    let samples: i64 =
        sqlx::query_scalar("SELECT count(*) FROM connector_sample WHERE instance_id = 'sys-wipe'")
            .fetch_one(&w.e.owner)
            .await
            .unwrap();
    let results: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM connector_contract_result WHERE instance_id = 'sys-wipe'",
    )
    .fetch_one(&w.e.owner)
    .await
    .unwrap();
    assert_eq!((creds, samples, results), (0, 0, 1));

    // pending OAuth states are consumed; already consumed ones stay consumed
    let unconsumed: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM connector_oauth_state \
          WHERE tenant_id = $1 AND instance_id = 'sys-wipe' AND consumed_at IS NULL",
    )
    .bind(w.t)
    .fetch_one(&w.e.owner)
    .await
    .unwrap();
    assert_eq!(unconsumed, 0);

    // the audit row lists non-secret counts and never the credential value
    let details = audit_details(&w, "connector.instance.archive").await;
    assert_eq!(details["label"], "Shop sys-wipe", "{details}");
    assert_eq!(details["template"], "test_shop", "{details}");
    assert_eq!(details["version"], "3", "{details}");
    assert_eq!(details["env"], "test", "{details}");
    assert_eq!(details["stub"], false, "{details}");
    assert_eq!(details["credentials_deleted"], 1, "{details}");
    assert_eq!(details["samples_deleted"], 1, "{details}");
    assert_eq!(details["oauth_states_consumed"], 1, "{details}");
    assert_eq!(details["contract_results_kept"], 1, "{details}");
    let text: String = sqlx::query_scalar(
        "SELECT coalesce(string_agg(to_jsonb(a)::text, ''), '') FROM audit_event a",
    )
    .fetch_one(&w.e.owner)
    .await
    .unwrap();
    assert!(!text.contains(secret), "the audit log carries the secret");
    assert!(
        agent_api::audit::vocab::TENANT.contains(&"connector.instance.archive"),
        "the archive action is in the audit vocabulary"
    );
}

#[tokio::test]
async fn archived_callback_is_404_and_the_guard_is_terminal() {
    let w = world().await;
    create_instance(&w, "sys-guard").await;
    // a pending state exists at archive time and is consumed by the archive
    insert_oauth_state(&w, "sys-guard", "at-archive", false).await;
    let (s, b) = archive(&w, &w.im, "sys-guard", "sys-guard").await;
    assert_eq!(s, StatusCode::OK, "{b}");

    // a state inserted after the archive (a race): the public callback consumes it and then treats the
    // archived system as gone (303 with oauth_error=instance_not_found, empty body)
    insert_oauth_state(&w, "sys-guard", "after-archive", false).await;
    let resp =
        w.e.app
            .clone()
            .oneshot(get(
                "/api/connectors/oauth/callback?state=after-archive&code=x",
                None,
            ))
            .await
            .unwrap();
    assert_eq!(resp.status(), StatusCode::SEE_OTHER);
    let location = resp
        .headers()
        .get("location")
        .and_then(|v| v.to_str().ok())
        .unwrap_or("")
        .to_string();
    assert!(
        location.contains("oauth_error=instance_not_found"),
        "{location}"
    );
    let body = resp.into_body().collect().await.unwrap().to_bytes();
    assert!(body.is_empty(), "callback body must be empty");

    // the terminal guard binds the owner too
    for sql in [
        "UPDATE connector_instance SET label = 'changed' WHERE id = 'sys-guard'",
        "UPDATE connector_instance SET archived_at = NULL, archived_by = NULL WHERE id = 'sys-guard'",
    ] {
        let err = sqlx::query(sql).execute(&w.e.owner).await.unwrap_err();
        assert_eq!(sqlstate(&err).as_deref(), Some("P0001"), "{sql}: {err}");
        assert_eq!(
            err.as_database_error().map(|d| d.message().to_string()),
            Some("connector_instance_archived".to_string()),
            "{sql}"
        );
        assert_eq!(ApiError::from(err).code(), "connector_instance_archived");
    }
    // the pair CHECK refuses a half-filled archive state
    let err = sqlx::query(
        "INSERT INTO connector_instance (tenant_id, id, label, template_scope, template_key, template_version, \
                env, base_url, stub, platform, status, created_by, archived_at) \
         VALUES ($1, 'half-archived', 'Half', 'platform', 'test_shop', '3', 'test', '', true, false, \
                 'untested', 'test', now())",
    )
    .bind(w.t)
    .execute(&w.e.owner)
    .await
    .unwrap_err();
    assert_eq!(sqlstate(&err).as_deref(), Some("23514"), "{err}");
}

#[tokio::test]
async fn archive_unblocks_tenant_template_retirement_and_excludes_responses() {
    let w = world().await;
    generic_rest(&w.e).await.unwrap();
    // an active tenant template with one read op
    let (s, b) = call(
        &w,
        &w.im,
        "POST",
        "/api/connections/templates",
        json!({
            "key": "acme_desk", "label": "Acme Desk", "kind": "custom",
            "auth_kind": "api_key_header", "description": "Our helpdesk"
        }),
    )
    .await;
    assert_eq!(s, StatusCode::CREATED, "{b}");
    let ops = json!([{
        "object": "case", "verb": "read", "variant": "*", "method": "get",
        "path": "/tickets/{{canonical.case_id}}", "request": "",
        "field_map": [
            {"path": "$.data.ticket_type", "field": "case_type", "transform": "lowercase"},
            {"path": "$.data.status", "field": "status", "transform": "lowercase"},
            {"path": "$.data.agent_group", "field": "queue", "transform": "none"}
        ],
        "status_map": [], "idempotency": {"kind": "nat"}
    }]);
    let (s, b) = call(
        &w,
        &w.im,
        "PUT",
        "/api/connections/templates/acme_desk/1",
        json!({
            "label": "Acme Desk", "description": "Our helpdesk",
            "credential_schema": [{"name": "api_key", "label": "API key", "secret": true}],
            "ops": ops
        }),
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{b}");
    let (s, b) = call(
        &w,
        &w.im,
        "POST",
        "/api/connections/templates/acme_desk/1/validate",
        json!({}),
    )
    .await;
    assert_eq!((s, b.clone()), (StatusCode::OK, json!([])), "{b}");
    let (s, b) = call(
        &w,
        &w.im,
        "POST",
        "/api/connections/templates/acme_desk/1/contract-tests",
        json!({}),
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{b}");
    assert_eq!(b["status"], "green", "{b}");
    let (s, b) = call(
        &w,
        &w.im,
        "POST",
        "/api/connections/templates/acme_desk/1/status",
        json!({"status": "active"}),
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{b}");
    assert_eq!(b["status"], "active", "{b}");

    // a system pinned to the tenant template, with a stored contract response on its history
    let (s, b) = call(
        &w,
        &w.im,
        "POST",
        "/api/connections/systems",
        json!({
            "id": "acme-one", "label": "Acme one", "template_key": "acme_desk",
            "template_version": "1", "env": "test", "base_url": "", "env_ids": {},
            "max_rps": null, "stub": true
        }),
    )
    .await;
    assert_eq!(s, StatusCode::CREATED, "{b}");
    assert_eq!(b["template_scope"], "tenant", "{b}");
    sqlx::query(
        "INSERT INTO connector_contract_result (tenant_id, instance_id, op, env, side_effect, outcome, response) \
         VALUES ($1, 'acme-one', 'case.read', 'test', 'R', 'green', '{\"data\": {\"ticket_type\": \"x\"}}')",
    )
    .bind(w.t)
    .execute(&w.e.owner)
    .await
    .unwrap();

    // while pinned: usage lists it, retire is 409 template_in_use, recorded_responses reads it
    let (s, b) = send(
        &w.e.app,
        get("/api/connections/templates/usage", Some(&w.obs)),
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{b}");
    assert!(
        b["pins"]
            .as_array()
            .unwrap()
            .iter()
            .any(|p| p["instance_id"] == "acme-one"),
        "{b}"
    );
    let (s, b) = call(
        &w,
        &w.im,
        "POST",
        "/api/connections/templates/acme_desk/1/status",
        json!({"status": "retired"}),
    )
    .await;
    assert_eq!(
        (s, code(&b)),
        (StatusCode::CONFLICT, "template_in_use"),
        "{b}"
    );
    let mut tx = begin_scoped(&w.e.state.db, w.t).await.unwrap();
    let recorded = tenant_templates::recorded_responses(&mut tx, "acme_desk")
        .await
        .unwrap();
    tx.rollback().await.unwrap();
    assert!(recorded.contains_key("case.read"), "{recorded:?}");

    // archive the pinned system: usage drops it, recorded responses exclude it, retire succeeds
    let (s, b) = archive(&w, &w.im, "acme-one", "acme-one").await;
    assert_eq!(s, StatusCode::OK, "{b}");
    let (s, b) = send(
        &w.e.app,
        get("/api/connections/templates/usage", Some(&w.obs)),
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{b}");
    assert!(
        b["pins"]
            .as_array()
            .unwrap()
            .iter()
            .all(|p| p["instance_id"] != "acme-one"),
        "{b}"
    );
    let mut tx = begin_scoped(&w.e.state.db, w.t).await.unwrap();
    let recorded = tenant_templates::recorded_responses(&mut tx, "acme_desk")
        .await
        .unwrap();
    tx.rollback().await.unwrap();
    assert!(recorded.is_empty(), "{recorded:?}");
    // the pinned_by check reads the same live rows, so the active template retires now
    let (s, b) = call(
        &w,
        &w.im,
        "POST",
        "/api/connections/templates/acme_desk/1/status",
        json!({"status": "retired"}),
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{b}");
    assert_eq!(b["status"], "retired", "{b}");
}

#[tokio::test]
async fn tenant_erase_removes_an_archived_instance_and_its_history() {
    let w = world().await;
    create_instance(&w, "sys-erase").await;
    sqlx::query(
        "INSERT INTO connector_contract_result (tenant_id, instance_id, op, env, side_effect, outcome) \
         VALUES ($1, 'sys-erase', 'order.read', 'test', 'R', 'green')",
    )
    .bind(w.t)
    .execute(&w.e.owner)
    .await
    .unwrap();
    let (s, b) = archive(&w, &w.im, "sys-erase", "sys-erase").await;
    assert_eq!(s, StatusCode::OK, "{b}");
    // the purge must still delete an archived instance and its retained rows (the guard is disabled for erasure)
    sqlx::query("SELECT agent_tenant_purge($1)")
        .bind(w.t)
        .execute(&w.e.owner)
        .await
        .unwrap();
    for table in ["connector_instance", "connector_contract_result"] {
        let left: i64 = sqlx::query_scalar(sqlx::AssertSqlSafe(format!(
            "SELECT count(*) FROM {table} WHERE tenant_id = $1"
        )))
        .bind(w.t)
        .fetch_one(&w.e.owner)
        .await
        .unwrap();
        assert_eq!(left, 0, "{table} still holds rows");
    }
}

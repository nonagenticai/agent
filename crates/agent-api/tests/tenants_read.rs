//! B1 T10: the tenant registry, portfolio, one tenant and its users, licence, provisioning rows, stored offboard and
//! footprint (crate::routes::tenants). Real Postgres 18 (one container for this binary).
use crate::common;
use crate::redis_env;

use axum::http::StatusCode;
use common::{get, insert_tenant, insert_user, person, send, super_admin};
use serde_json::{Value, json};
use sqlx::PgPool;
use uuid::Uuid;

async fn insert_job(db: &PgPool, tenant: Uuid, key: &str) {
    sqlx::query(
        "INSERT INTO jobs (tenant_id, key, label, pins, created_by) VALUES ($1, $2, $2, '[]', 'test')",
    )
    .bind(tenant)
    .bind(key)
    .execute(db)
    .await
    .unwrap();
}

async fn insert_row(db: &PgPool, tenant: Uuid, target: &str, key: &str, status: &str) {
    let op = if target == "licences" {
        "licence_ensure"
    } else {
        "store_ensure"
    };
    sqlx::query(
        "INSERT INTO provision_outbox (tenant_id, target, op, dedupe_key, status, last_error_code, created_by) \
         VALUES ($1, $2, $3, $4, $5::provision_status, \
                 CASE WHEN $5 IN ('failed', 'dead') THEN 'upstream_5xx' END, 'test')",
    )
    .bind(tenant)
    .bind(target)
    .bind(op)
    .bind(key)
    .bind(status)
    .execute(db)
    .await
    .unwrap();
}

async fn set_user(db: &PgPool, sub: &str, set: &str) {
    sqlx::query(sqlx::AssertSqlSafe(format!(
        "UPDATE users SET {set} WHERE sub = $1"
    )))
    .bind(sub)
    .execute(db)
    .await
    .unwrap();
}

fn item(body: &Value, id: Uuid) -> &Value {
    body["items"]
        .as_array()
        .unwrap()
        .iter()
        .find(|r| r["id"] == id.to_string())
        .unwrap_or_else(|| panic!("{id} not listed: {body}"))
}

fn portfolio_of(rows: &[Value], t: Uuid) -> &Value {
    rows.iter()
        .find(|r| r["tenant_id"] == t.to_string())
        .unwrap_or_else(|| panic!("{t} not in the portfolio"))
}

#[tokio::test]
async fn registry_counts_jobs_users_and_worst_badge() {
    let e = common::env().await;
    let (a, b) = (Uuid::new_v4(), Uuid::new_v4());
    insert_tenant(&e.owner, a, "Alpha").await;
    insert_tenant(&e.owner, b, "Beta").await;
    insert_job(&e.owner, a, "faq_agent").await;
    insert_job(&e.owner, a, "billing").await;
    insert_user(&e.owner, "u-admin", a, "tenant_admin").await;
    insert_user(&e.owner, "u-user", a, "tenant_user").await;
    insert_user(&e.owner, "u-off", a, "tenant_user").await;
    insert_user(&e.owner, "u-new", a, "tenant_user").await;
    set_user(&e.owner, "u-off", "disabled_at = now()").await;
    set_user(&e.owner, "u-new", "invited_at = now()").await;
    insert_row(&e.owner, a, "strata_rag", "k1", "pending").await;
    insert_row(&e.owner, a, "strata_ingest", "k2", "failed").await;
    insert_row(&e.owner, a, "licences", "k3", "dead").await;
    insert_row(&e.owner, a, "licences", "k4", "dead").await;
    insert_row(&e.owner, b, "strata_rag", "k1", "succeeded").await;

    let (s, body) = send(&e.app, get("/api/tenants", Some(&super_admin()))).await;
    assert_eq!(s, StatusCode::OK, "{body}");
    let ra = item(&body, a);
    assert_eq!(ra["name"], "Alpha");
    assert_eq!(ra["jobs"], 2);
    assert_eq!(ra["users"], 3, "enabled members, invited included: {ra}");
    assert_eq!(ra["provisioning"], "dead");
    assert_eq!(ra["provisioning_count"], 2);
    assert_eq!(ra["residency"], "eu");
    assert_eq!(ra["licence"]["status"], "none");
    let rb = item(&body, b);
    assert_eq!(rb["jobs"], 0);
    assert_eq!(rb["provisioning"], "ok");
    assert_eq!(rb["provisioning_count"], 0);
    assert!(body["next"].is_null());

    // failed beats pending once nothing is dead
    sqlx::query("UPDATE provision_outbox SET status = 'cancelled' WHERE status = 'dead'")
        .execute(&e.owner)
        .await
        .unwrap();
    let (_, body) = send(&e.app, get("/api/tenants", Some(&super_admin()))).await;
    assert_eq!(item(&body, a)["provisioning"], "failed");
    assert_eq!(item(&body, a)["provisioning_count"], 1);
}

#[tokio::test]
async fn webhook_delivery_rows_do_not_colour_the_provisioning_badge() {
    let e = common::env().await;
    let a = Uuid::new_v4();
    insert_tenant(&e.owner, a, "Webhooks").await;
    insert_row(&e.owner, a, "strata_rag", "ok", "succeeded").await;
    // a failed connector webhook delivery is a drainer retry, not a failed tenant provision
    sqlx::query(
        "INSERT INTO provision_outbox (tenant_id, target, op, dedupe_key, status, last_error_code, created_by) \
         VALUES ($1, $2, 'connector_webhook', 'wh1', 'failed'::provision_status, 'http_405', 'test')",
    )
    .bind(a)
    .bind(Uuid::new_v4().to_string())
    .execute(&e.owner)
    .await
    .unwrap();

    let (s, body) = send(&e.app, get("/api/tenants", Some(&super_admin()))).await;
    assert_eq!(s, StatusCode::OK, "{body}");
    let ra = item(&body, a);
    assert_eq!(ra["provisioning"], "ok", "{ra}");
    assert_eq!(ra["provisioning_count"], 0, "{ra}");
}

#[tokio::test]
async fn archived_hidden_unless_included() {
    let e = common::env().await;
    let (live, gone) = (Uuid::new_v4(), Uuid::new_v4());
    insert_tenant(&e.owner, live, "Live").await;
    insert_tenant(&e.owner, gone, "Gone").await;
    sqlx::query("UPDATE tenants SET status = 'archived', archived_at = now() WHERE id = $1")
        .bind(gone)
        .execute(&e.owner)
        .await
        .unwrap();
    let ids = |b: &Value| -> Vec<String> {
        b["items"]
            .as_array()
            .unwrap()
            .iter()
            .map(|r| r["id"].as_str().unwrap().to_string())
            .collect()
    };
    let (_, body) = send(&e.app, get("/api/tenants", Some(&super_admin()))).await;
    assert_eq!(ids(&body), [live.to_string()]);
    let (_, body) = send(
        &e.app,
        get("/api/tenants?include_archived=true", Some(&super_admin())),
    )
    .await;
    assert_eq!(ids(&body).len(), 2);
    assert_eq!(item(&body, gone)["status"], "archived");
    let (s, body) = send(
        &e.app,
        get("/api/tenants?include_archived=maybe", Some(&super_admin())),
    )
    .await;
    assert_eq!(s, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
}

/// The portfolio's `on_bus` is the bus fact the job status reports: true when the bus answers, false when it does not
/// (here: no `REDIS_URL` at all, and an address nothing listens on).
#[tokio::test]
async fn portfolio_on_bus_follows_the_bus() {
    let vars = redis_env::api_vars("tenants-portfolio-bus").await;
    let up = common::env_with(|v| v.extend(vars.clone())).await;
    let dead = redis_env::dead_addr().await;
    let down = common::env_with(|v| {
        v.insert("REDIS_URL".to_string(), format!("redis://{dead}"));
    })
    .await;
    for (e, want) in [(up, true), (down, false)] {
        let t = Uuid::new_v4();
        insert_tenant(&e.owner, t, "Bus").await;
        insert_job(&e.owner, t, "faq_agent").await;
        for path in [
            "/api/tenants?view=portfolio".to_string(),
            format!("/api/tenants/{t}/footprint"),
        ] {
            let (s, body) = send(&e.app, get(&path, Some(&super_admin()))).await;
            assert_eq!(s, StatusCode::OK, "{body}");
            let p = if body.is_array() {
                portfolio_of(body.as_array().unwrap(), t).clone()
            } else {
                body["portfolio"].clone()
            };
            assert_eq!(p["jobs"][0]["on_bus"], want, "{path}: {body}");
        }
    }
}

#[tokio::test]
async fn portfolio_stage_provisioning_while_rows_open() {
    let e = common::env().await;
    let (busy, done) = (Uuid::new_v4(), Uuid::new_v4());
    insert_tenant(&e.owner, busy, "Busy").await;
    insert_tenant(&e.owner, done, "Done").await;
    insert_user(&e.owner, "u-owner", busy, "tenant_admin").await;
    insert_job(&e.owner, busy, "faq_agent").await;
    insert_row(&e.owner, busy, "strata_rag", "k1", "pending").await;
    insert_row(&e.owner, done, "strata_rag", "k1", "succeeded").await;

    let (s, body) = send(
        &e.app,
        get("/api/tenants?view=portfolio", Some(&super_admin())),
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{body}");
    let rows = body.as_array().expect("portfolio is an array");
    let p = portfolio_of(rows, busy);
    assert_eq!(p["stage"], "provisioning");
    assert_eq!(p["owners"][0]["sub"], "u-owner");
    assert_eq!(p["members"]["admins"], 1);
    assert_eq!(p["jobs"][0]["key"], "faq_agent");
    assert_eq!(p["jobs"][0]["on_bus"], false);
    let rag = p["provision"]
        .as_array()
        .unwrap()
        .iter()
        .find(|r| r["target"] == "strata_rag")
        .unwrap();
    assert_eq!(rag["status"], "pending");
    assert!(
        p["provision"]
            .as_array()
            .unwrap()
            .iter()
            .any(|r| r["target"] == "licences" && r["status"].is_null())
    );
    assert!(
        p["attention"]
            .as_array()
            .unwrap()
            .iter()
            .any(|a| a["kind"] == "provisioning")
    );
    assert_eq!(portfolio_of(rows, done)["stage"], "active");

    // once the row succeeded the stage is the tenant status
    sqlx::query("UPDATE provision_outbox SET status = 'succeeded' WHERE tenant_id = $1")
        .bind(busy)
        .execute(&e.owner)
        .await
        .unwrap();
    let (_, body) = send(
        &e.app,
        get("/api/tenants?view=portfolio", Some(&super_admin())),
    )
    .await;
    assert_eq!(
        portfolio_of(body.as_array().unwrap(), busy)["stage"],
        "active"
    );
    let (s, body) = send(&e.app, get("/api/tenants?view=nope", Some(&super_admin()))).await;
    assert_eq!(s, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(body["error"]["code"], "invalid_view");
}

#[tokio::test]
async fn tenant_read_member_own_only() {
    let e = common::env().await;
    let (a, b) = (Uuid::new_v4(), Uuid::new_v4());
    insert_tenant(&e.owner, a, "Alpha").await;
    insert_tenant(&e.owner, b, "Beta").await;
    insert_user(&e.owner, "u-a", a, "tenant_user").await;
    let own = format!("/api/tenants/{a}");
    let (s, body) = send(&e.app, get(&own, Some(&person("u-a", &[])))).await;
    assert_eq!(s, StatusCode::OK, "{body}");
    assert_eq!(body["id"], a.to_string());
    assert_eq!(body["residency"], "eu");
    assert_eq!(body["industry"], "unassigned");
    assert_eq!(body["licence"]["status"], "none");
    let (s, body) = send(
        &e.app,
        get(&format!("/api/tenants/{b}"), Some(&person("u-a", &[]))),
    )
    .await;
    assert_eq!(s, StatusCode::FORBIDDEN);
    assert_eq!(body["error"]["code"], "forbidden");
    assert_eq!(
        send(&e.app, get(&own, Some(&person("u-nobody", &[]))))
            .await
            .1["error"]["code"],
        "not_provisioned"
    );
    let (s, _) = send(
        &e.app,
        get(&format!("/api/tenants/{b}"), Some(&super_admin())),
    )
    .await;
    assert_eq!(s, StatusCode::OK);
    let (s, body) = send(
        &e.app,
        get(
            &format!("/api/tenants/{}", Uuid::new_v4()),
            Some(&super_admin()),
        ),
    )
    .await;
    assert_eq!(s, StatusCode::NOT_FOUND);
    assert_eq!(body["error"]["code"], "tenant_not_found");
    let (s, body) = send(&e.app, get("/api/tenants/nope", Some(&super_admin()))).await;
    assert_eq!(s, StatusCode::BAD_REQUEST);
    assert_eq!(body["error"]["code"], "invalid_tenant_id");
}

#[tokio::test]
async fn users_list_includes_disabled_and_invited() {
    let e = common::env().await;
    let a = Uuid::new_v4();
    insert_tenant(&e.owner, a, "Alpha").await;
    insert_user(&e.owner, "u-admin", a, "tenant_admin").await;
    insert_user(&e.owner, "u-off", a, "tenant_user").await;
    insert_user(&e.owner, "u-new", a, "tenant_user").await;
    set_user(
        &e.owner,
        "u-off",
        "disabled_at = now(), email = 'off@example.test', title = 'Agent'",
    )
    .await;
    set_user(&e.owner, "u-new", "invited_at = now()").await;
    let (s, body) = send(
        &e.app,
        get(
            &format!("/api/tenants/{a}/users"),
            Some(&person("u-admin", &[])),
        ),
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{body}");
    let items = body["items"].as_array().unwrap();
    assert_eq!(items.len(), 3);
    let off = items.iter().find(|u| u["sub"] == "u-off").unwrap();
    assert!(off["disabled_at"].is_string());
    assert_eq!(off["email"], "off@example.test");
    assert_eq!(off["title"], "Agent");
    assert_eq!(off["tenant_id"], a.to_string());
    assert!(off["created_at"].is_string());
    let new = items.iter().find(|u| u["sub"] == "u-new").unwrap();
    assert!(new["invited_at"].is_string());
    assert!(new["disabled_at"].is_null());
    assert_eq!(new["email"], "", "a missing address reads as empty");
}

#[tokio::test]
async fn licence_never_returns_the_token() {
    let e = common::env().await;
    let a = Uuid::new_v4();
    insert_tenant(&e.owner, a, "Alpha").await;
    insert_user(&e.owner, "u-a", a, "tenant_admin").await;
    let secret = "v2:gone:c2VhbGVkLXRva2VuLW5ldmVyLXNlbnQtdG8tYS1jbGllbnQ";
    sqlx::query(
        "UPDATE tenants SET licence_id = 'lic-tenant-1', licence_token_encrypted = $2 WHERE id = $1",
    )
    .bind(a)
    .bind(secret)
    .execute(&e.owner)
    .await
    .unwrap();
    let (s, body) = send(
        &e.app,
        get(&format!("/api/tenants/{a}/licence"), Some(&super_admin())),
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{body}");
    assert_eq!(body["licence"]["licence_id"], "lic-tenant-1");
    assert_eq!(body["licence"]["app"], "agent");
    assert_eq!(body["verdict"]["status"], "active");
    assert_eq!(body["verdict"]["fails_closed"], false);
    for uri in [
        format!("/api/tenants/{a}/licence"),
        format!("/api/tenants/{a}"),
        "/api/tenants".to_string(),
        format!("/api/tenants/{a}/footprint"),
    ] {
        let (s, body) = send(&e.app, get(&uri, Some(&super_admin()))).await;
        assert_eq!(s, StatusCode::OK, "{uri}: {body}");
        let text = body.to_string();
        assert!(
            !text.contains(secret) && !text.contains("c2VhbGVk"),
            "{uri} leaked the token: {text}"
        );
    }
    let (_, body) = send(
        &e.app,
        get(&format!("/api/tenants/{a}"), Some(&person("u-a", &[]))),
    )
    .await;
    assert_eq!(body["licence"]["status"], "active");
    assert!(!body.to_string().contains("c2VhbGVk"));
    // no licence stored: both null
    let b = Uuid::new_v4();
    insert_tenant(&e.owner, b, "Beta").await;
    let (_, body) = send(
        &e.app,
        get(&format!("/api/tenants/{b}/licence"), Some(&super_admin())),
    )
    .await;
    assert!(
        body["licence"].is_null() && body["verdict"].is_null(),
        "{body}"
    );
}

#[tokio::test]
async fn licence_read_reports_the_stored_verdict_kid() {
    let e = common::env().await;
    let a = Uuid::new_v4();
    insert_tenant(&e.owner, a, "Alpha").await;
    sqlx::query(
        "UPDATE tenants SET licence_id = 'lic-tenant-kid', \
                licence_token_encrypted = 'v2:v1:c2VhbGVk' WHERE id = $1",
    )
    .bind(a)
    .execute(&e.owner)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO tenant_licence_verdict \
            (tenant_id, status, reason, licence_id, plan, kid, platform_owned, checked_at) \
         VALUES ($1, 'active', NULL, 'lic-tenant-kid', 'byo', 'v1', false, now())",
    )
    .bind(a)
    .execute(&e.owner)
    .await
    .unwrap();
    let (s, body) = send(
        &e.app,
        get(&format!("/api/tenants/{a}/licence"), Some(&super_admin())),
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{body}");
    assert_eq!(body["licence"]["kid"], "v1", "{body}");
    assert_eq!(body["licence"]["plan"], "byo", "{body}");
    assert_eq!(body["licence"]["introspect_status"], "active", "{body}");
    assert_eq!(body["verdict"]["kid"], "v1", "{body}");
    assert_eq!(body["verdict"]["status"], "active", "{body}");
    let (detail_status, detail) = send(
        &e.app,
        get(&format!("/api/tenants/{a}"), Some(&super_admin())),
    )
    .await;
    assert_eq!(detail_status, StatusCode::OK, "{detail}");
    assert_eq!(detail["licence"]["kid"], "v1", "{detail}");
    sqlx::query(
        "UPDATE tenant_licence_verdict SET status = 'expired', plan = 'commercial' \
          WHERE tenant_id = $1",
    )
    .bind(a)
    .execute(&e.owner)
    .await
    .unwrap();
    let (s, body) = send(
        &e.app,
        get(&format!("/api/tenants/{a}/licence"), Some(&super_admin())),
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{body}");
    assert_eq!(body["licence"]["introspect_status"], "inactive", "{body}");
    assert_eq!(body["licence"]["plan"], "commercial", "{body}");
    assert_eq!(body["verdict"]["status"], "expired", "{body}");
}

#[tokio::test]
async fn licence_read_surfaces_app_licence_status_and_errors() {
    let e = common::env().await;
    let a = Uuid::new_v4();
    insert_tenant(&e.owner, a, "Alpha").await;
    sqlx::query(
        "INSERT INTO tenant_app_licence (tenant_id, app_key, licence_id, provisioned_at, last_error) \
         VALUES ($1, 'inference-router', 'lic-ir', now(), NULL), \
                ($1, 'strata-rag', NULL, NULL, 'bundle_ensure_failed: licences bundle ensure failed: timed out')",
    )
    .bind(a)
    .execute(&e.owner)
    .await
    .unwrap();
    let (s, body) = send(
        &e.app,
        get(&format!("/api/tenants/{a}/licence"), Some(&super_admin())),
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{body}");
    let apps = body["app_licences"].as_array().unwrap();
    assert_eq!(apps.len(), 2, "{body}");
    let router = apps
        .iter()
        .find(|r| r["app_key"] == "inference-router")
        .unwrap();
    assert_eq!(router["licence_id"], "lic-ir");
    assert!(router["provisioned_at"].is_string());
    assert!(router["last_error"].is_null());
    let rag = apps.iter().find(|r| r["app_key"] == "strata-rag").unwrap();
    assert!(rag["licence_id"].is_null());
    assert!(rag["provisioned_at"].is_null());
    assert!(rag["refused_at"].is_null());
    assert_eq!(
        rag["last_error"], "bundle_ensure_failed: licences bundle ensure failed: timed out",
        "{body}"
    );
}

#[tokio::test]
async fn footprint_history_filters_lifecycle_actions() {
    let e = common::env().await;
    let a = Uuid::new_v4();
    insert_tenant(&e.owner, a, "Alpha").await;
    for (action, status) in [
        ("tenant.create", "success"),
        ("user.add", "success"),
        ("execute", "success"),
        ("provision.failed", "failure"),
        ("connection.test", "success"),
        ("job.create", "success"),
    ] {
        sqlx::query(
            "INSERT INTO audit_event (tenant_id, actor_id, actor_type, action, resource_type, resource_id, status) \
             VALUES ($1, 'u-super', 'human', $2, 'x', 'r-1', $3)",
        )
        .bind(a)
        .bind(action)
        .bind(status)
        .execute(&e.owner)
        .await
        .unwrap();
    }
    let (s, body) = send(
        &e.app,
        get(&format!("/api/tenants/{a}/footprint"), Some(&super_admin())),
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{body}");
    let actions: Vec<&str> = body["history"]
        .as_array()
        .unwrap()
        .iter()
        .map(|h| h["action"].as_str().unwrap())
        .collect();
    assert_eq!(
        actions,
        [
            "job.create",
            "provision.failed",
            "user.add",
            "tenant.create"
        ],
        "newest first, lifecycle actions only"
    );
    let failed = &body["history"][1];
    assert_eq!(failed["ok"], false);
    assert_eq!(body["tenant_id"], a.to_string());
    assert_eq!(body["portfolio"]["tenant_id"], a.to_string());
    let slots = body["slots"].as_array().unwrap();
    assert_eq!(slots.len(), 6, "the six carrier slots are listed");
    assert!(slots.iter().all(|s| s["configured"] == false), "{slots:?}");
    assert_eq!(body["bundle"]["key"], "agent");
    assert_eq!(
        body["bundle"]["apps"],
        json!(["strata-rag", "strata-ingest"])
    );
    let (s, body) = send(
        &e.app,
        get(
            &format!("/api/tenants/{}/footprint", Uuid::new_v4()),
            Some(&super_admin()),
        ),
    )
    .await;
    assert_eq!(s, StatusCode::NOT_FOUND);
    assert_eq!(body["error"]["code"], "tenant_not_found");
}

#[tokio::test]
async fn platform_reads_need_super_admin() {
    let e = common::env().await;
    let a = Uuid::new_v4();
    insert_tenant(&e.owner, a, "Alpha").await;
    insert_user(&e.owner, "u-admin", a, "tenant_admin").await;
    insert_job(&e.owner, a, "faq_agent").await;
    insert_row(&e.owner, a, "strata_rag", "k1", "failed").await;
    let admin = person("u-admin", &[]);
    for uri in [
        "/api/tenants".to_string(),
        "/api/tenants?view=portfolio".to_string(),
        format!("/api/tenants/{a}/jobs"),
        format!("/api/tenants/{a}/licence"),
        format!("/api/tenants/{a}/provisioning"),
        format!("/api/tenants/{a}/offboard"),
        format!("/api/tenants/{a}/footprint"),
    ] {
        let (s, body) = send(&e.app, get(&uri, Some(&admin))).await;
        assert_eq!(s, StatusCode::FORBIDDEN, "{uri}: {body}");
        assert_eq!(body["error"]["code"], "super_admin_required", "{uri}");
    }
    let sa = super_admin();
    let (s, body) = send(&e.app, get(&format!("/api/tenants/{a}/jobs"), Some(&sa))).await;
    assert_eq!(s, StatusCode::OK, "{body}");
    assert_eq!(body["items"][0]["key"], "faq_agent");
    assert_eq!(body["items"][0]["current_release"], Value::Null);
    let (s, body) = send(
        &e.app,
        get(&format!("/api/tenants/{a}/provisioning"), Some(&sa)),
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{body}");
    let row = &body[0];
    assert_eq!(row["status"], "failed");
    assert_eq!(row["last_error"]["code"], "upstream_5xx");
    assert!(row.get("payload").is_none());
    let (s, body) = send(
        &e.app,
        get(&format!("/api/tenants/{a}/offboard"), Some(&sa)),
    )
    .await;
    // B1b T9: never offboarded = 200 null; an unknown tenant stays 404
    assert_eq!(s, StatusCode::OK, "{body}");
    assert_eq!(body, Value::Null);
    let ghost = Uuid::new_v4();
    let (s, body) = send(
        &e.app,
        get(&format!("/api/tenants/{ghost}/offboard"), Some(&sa)),
    )
    .await;
    assert_eq!(s, StatusCode::NOT_FOUND, "{body}");
    assert_eq!(body["error"]["code"], "tenant_not_found");
}

#[tokio::test]
async fn licence_summaries_use_the_stored_verdict() {
    let e = common::env().await;
    let a = Uuid::new_v4();
    insert_tenant(&e.owner, a, "Alpha").await;
    insert_user(&e.owner, "u-admin", a, "tenant_admin").await;
    sqlx::query("UPDATE tenants SET licence_id = 'lic-a' WHERE id = $1")
        .bind(a)
        .execute(&e.owner)
        .await
        .unwrap();
    sqlx::query(
        "INSERT INTO tenant_licence_verdict \
            (tenant_id, status, reason, licence_id, plan, kid, platform_owned) \
         VALUES ($1, 'inactive', 'license_unavailable', 'lic-a', 'byo', 'k1', true)",
    )
    .bind(a)
    .execute(&e.owner)
    .await
    .unwrap();
    let sa = super_admin();
    let (s, body) = send(&e.app, get("/api/tenants", Some(&sa))).await;
    assert_eq!(s, StatusCode::OK, "{body}");
    let row = item(&body, a);
    assert_eq!(row["licence"]["status"], "inactive", "{row}");
    assert_eq!(row["licence"]["plan"], "byo", "{row}");
    assert_eq!(row["licence"]["kid"], "k1", "{row}");
    assert_eq!(row["licence"]["platform_owned"], true, "{row}");

    let (s, body) = send(
        &e.app,
        get("/api/tenant/overview", Some(&person("u-admin", &[]))),
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{body}");
    assert_eq!(body["tenant"]["licence"]["status"], "inactive", "{body}");
    assert_eq!(body["tenant"]["licence"]["plan"], "byo", "{body}");
    assert_eq!(body["tenant"]["licence"]["kid"], "k1", "{body}");
    assert_eq!(body["tenant"]["licence"]["platform_owned"], true, "{body}");
    assert_eq!(body["licence"]["status"], "inactive", "{body}");
    assert_eq!(body["licence"]["kid"], "k1", "{body}");
    assert_eq!(body["licence"]["plan"], "byo", "{body}");
    assert_eq!(body["licence"]["platform_owned"], true, "{body}");

    // importing an existing tenant answers the same stored summary
    let (s, body) = send(
        &e.app,
        common::json(
            "POST",
            "/api/tenants/import",
            Some(&sa),
            json!({"id": a.to_string(), "name": "Alpha", "residency": "eu", "first_admin": "u-admin"}),
        ),
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{body}");
    assert_eq!(body["tenant"]["licence"]["status"], "inactive", "{body}");
    assert_eq!(body["tenant"]["licence"]["plan"], "byo", "{body}");
    assert_eq!(body["tenant"]["licence"]["kid"], "k1", "{body}");
    assert_eq!(body["tenant"]["licence"]["platform_owned"], true, "{body}");
}

#[tokio::test]
async fn portfolio_and_footprint_use_live_read_models() {
    let e = common::env().await;
    let offered = common::platform::offering(&e).await;
    let t = Uuid::new_v4();
    insert_tenant(&e.owner, t, "Live Co").await;
    let hash = format!("sha256:{}", "b".repeat(64));
    let job: Uuid = sqlx::query_scalar(
        "INSERT INTO jobs (tenant_id, key, label, pins, created_by) \
         VALUES ($1, 'live_agent', 'Live agent', $2, 'test') RETURNING id",
    )
    .bind(t)
    .bind(json!([{"layer": offered.job_layer, "version": offered.version - 1}]))
    .fetch_one(&e.owner)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO job_release (tenant_id, job_id, release_id, hash, bundle_hash, bundle, selection, pins, \
                                  provenance, requires, causes, state, approved_by, approved_at, released_by, \
                                  released_at, snapshot_kinds) \
         VALUES ($1, $2, 'cfg-2026-12-01.1', $3, $3, '{}', '{}', '[]', '{}', '{}', '{}', 'current', 'u-rm', \
                 now(), 'u-rm', now(), '{}')",
    )
    .bind(t)
    .bind(job)
    .bind(&hash)
    .execute(&e.owner)
    .await
    .unwrap();
    sqlx::query("UPDATE jobs SET current_release_id = 'cfg-2026-12-01.1' WHERE id = $1")
        .bind(job)
        .execute(&e.owner)
        .await
        .unwrap();
    let run_id: i64 = sqlx::query_scalar(
        "INSERT INTO generator_run (tenant_id, scope, industry, department, job_key, job_id, status, \
                                    current_step, funding, started_by) \
         VALUES ($1, 'tenant', 'retail', 'customer_service', 'live_agent', $2, 'running', 'journey', \
                 'tenant_byo', 'u-jd') RETURNING id",
    )
    .bind(t)
    .bind(job)
    .fetch_one(&e.owner)
    .await
    .unwrap();
    for (n, status, days_ago) in [(1, "resolved", 1), (2, "open", 1), (3, "resolved", 10)] {
        sqlx::query(
            "INSERT INTO agent_case (tenant_id, job_id, case_id, conversation_id, channel, env, draft_rev, \
                                     status, started_at) \
             VALUES ($1, $2, 'CS-' || $3::int8, 'conv-' || $3::int8, 'web_chat', 'prod', NULL, $4, \
                     now() - make_interval(days => $5))",
        )
        .bind(t)
        .bind(job)
        .bind(n)
        .bind(status)
        .bind(days_ago)
        .execute(&e.owner)
        .await
        .unwrap();
    }
    for (tokens, days_ago) in [(60i64, 1i32), (40, 2)] {
        sqlx::query(
            "INSERT INTO usage_event (tenant_id, job_id, event_key, occurred_at, source, use, actor, \
                                      provider_id, model, funding, tokens_in, tokens_out) \
             VALUES ($1, $2, $3, now() - make_interval(days => $4), 'turn', 'qualify', 'callers:web_chat', \
                     'internal', 'local-llm', 'local_gpu', $5, 0)",
        )
        .bind(t)
        .bind(job)
        .bind(Uuid::now_v7())
        .bind(days_ago)
        .bind(tokens)
        .execute(&e.owner)
        .await
        .unwrap();
    }
    // Eval usage is not the tenant's production conversation usage in the platform rollup.
    sqlx::query(
        "INSERT INTO usage_event (tenant_id, job_id, event_key, occurred_at, source, use, eval_run_id, actor, \
                                  provider_id, model, funding, tokens_in, tokens_out) \
         VALUES ($1, $2, $3, now() - make_interval(days => 1), 'eval', 'eval_subject', gen_random_uuid(), \
                 'u-designer', 'internal', 'local-llm', 'local_gpu', 5000, 0)",
    )
    .bind(t)
    .bind(job)
    .bind(Uuid::now_v7())
    .execute(&e.owner)
    .await
    .unwrap();

    let (s, body) = send(
        &e.app,
        get("/api/tenants?view=portfolio", Some(&super_admin())),
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{body}");
    let p = portfolio_of(body.as_array().unwrap(), t);
    let j = &p["jobs"][0];
    assert_eq!(j["key"], "live_agent");
    assert_eq!(j["release"]["id"], "cfg-2026-12-01.1", "{j}");
    assert_eq!(j["release"]["hash"], hash, "{j}");
    assert!(
        j["behind"].as_array().unwrap().iter().any(|b| {
            b["layer"].as_str() == Some(offered.job_layer)
                && b["pinned"] == offered.version - 1
                && b["latest"] == offered.version
        }),
        "{j}"
    );
    assert_eq!(j["generator"]["run"], json!(run_id), "{j}");
    assert_eq!(j["generator"]["status"], "running", "{j}");
    assert_eq!(j["generator"]["step"], "journey", "{j}");
    assert_eq!(j["cases_7d"], 2, "{j}");
    assert_eq!(j["containment_7d"].as_f64(), Some(0.5), "{j}");
    assert_eq!(p["usage_30d"]["turns"], 2, "{p}");
    assert_eq!(p["usage_30d"]["tokens"], 100, "{p}");
    assert!(p["usage_30d"]["last_day"].is_string(), "{p}");
    assert!(
        p["attention"]
            .as_array()
            .unwrap()
            .iter()
            .any(|a| a["kind"] == "pins_behind"),
        "{p}"
    );
    assert!(
        p["attention"]
            .as_array()
            .unwrap()
            .iter()
            .any(|a| a["kind"] == "generator"),
        "{p}"
    );

    sqlx::query(
        "INSERT INTO tenant_service_endpoint \
            (tenant_id, service, id, provider, api_format, destination_url, model, updated_by) \
         VALUES ($1, 'embedding', $2, 'openai_compatible', 'openai_embeddings', \
                 'https://embed.example/v1', 'bge-m3', 'test')",
    )
    .bind(t)
    .bind(Uuid::new_v4())
    .execute(&e.owner)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO tenant_service_endpoint \
            (tenant_id, service, id, provider, api_format, destination_url, model, \
             token_sealed, token_fpr, token_aad, updated_by) \
         VALUES ($1, 'llm_small', $2, 'My LLM', 'openai_chat', 'https://llm.example/v1', 'm', \
                 'v2:p1:AAAA', 'abcd1234', $1::text || ':service_token:' || $2::text, 'test')",
    )
    .bind(t)
    .bind(Uuid::new_v4())
    .execute(&e.owner)
    .await
    .unwrap();
    let (s, fp) = send(
        &e.app,
        get(&format!("/api/tenants/{t}/footprint"), Some(&super_admin())),
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{fp}");
    let slots = fp["slots"].as_array().unwrap();
    let embed = slots
        .iter()
        .find(|s| s["slot"] == "embed")
        .unwrap_or_else(|| panic!("no embed slot: {fp}"));
    assert_eq!(embed["service"], "strata_rag", "{embed}");
    assert_eq!(embed["configured"], true, "{embed}");
    assert_eq!(embed["model"], "bge-m3", "{embed}");
    assert_eq!(embed["version"], 1, "{embed}");
    assert_eq!(embed["drift"], false, "{embed}");
    assert!(
        !fp.as_object().unwrap().keys().any(|k| k.starts_with("llm")),
        "{fp}"
    );
    assert_eq!(fp["bundle"]["key"], "agent");
    assert_eq!(fp["bundle"]["apps"], json!(["strata-rag", "strata-ingest"]));
}

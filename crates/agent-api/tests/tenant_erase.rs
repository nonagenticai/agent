//! Tenant erasure (owner decision 2026-12-01): the guarded dry run and purge. The coverage test is the important
//! one: a migration that adds a `tenant_id` table must extend `agent_tenant_tables()`, or this test fails before the
//! purge silently leaves rows behind.
use crate::common;
use crate::common::conv;
use crate::common::{TestEnv, insert_tenant, insert_user, json as req, send, super_admin};

use axum::http::StatusCode;
use serde_json::{Value, json};
use sqlx::PgPool;
use uuid::Uuid;

const A: Uuid = Uuid::from_u128(0xaaaa_0000_0000_0000_0000_0000_0000_0001);
const B: Uuid = Uuid::from_u128(0xbbbb_0000_0000_0000_0000_0000_0000_0002);

async fn archived(db: &PgPool, id: Uuid, name: &str) {
    insert_tenant(db, id, name).await;
    sqlx::query(
        "UPDATE tenants SET status = 'archived', archived_at = now(), suspended_at = now() WHERE id = $1",
    )
    .bind(id)
    .execute(db)
    .await
    .unwrap();
}

async fn store(db: &PgPool, tenant: Uuid, key: &str) {
    sqlx::query(
        "INSERT INTO knowledge_store (tenant_id, id, key, label, kind, region, updated_by) \
         VALUES ($1, $2, $3, $3, 'leaf', 'eu', 'test')",
    )
    .bind(tenant)
    .bind(Uuid::new_v4())
    .bind(key)
    .execute(db)
    .await
    .unwrap();
}

async fn env_with_allowlist(ids: &[Uuid]) -> TestEnv {
    let list = ids
        .iter()
        .map(Uuid::to_string)
        .collect::<Vec<_>>()
        .join(",");
    // The erasure deletes the tenants' Keycloak identities too: point the identity client at the fake upstream
    // (an empty users list answers 404, which `delete_user` treats as already gone).
    let up = common::fakes::upstream().await;
    // The artifact purge: the fake store answers empty, and each erased tenant holds the `agent` bundle token
    // the purge is presented with (the tenant's own stored licence is revoked at offboard).
    let artifacts = common::artifacts_fake::artifacts().await;
    for id in ids {
        common::minter::grant_shared(*id, "agent", "artifact-purge-token");
    }
    common::env_with(|v| {
        v.insert("TENANT_ERASE_ALLOWLIST".into(), list);
        common::fakes::identity_env(&up, v);
        v.insert("ARTIFACTS_URL".into(), artifacts.url.clone());
    })
    .await
}

#[tokio::test]
async fn the_purge_lists_every_table_that_carries_tenant_id() {
    let e = common::env_with(|_| {}).await;
    // `tenant_erase` is the platform-only journal of the erasure itself: it carries the tenant id to record whom was
    // erased and deliberately OUTLIVES the tenant (no FK), so the purge must not delete it.
    let missing: Vec<String> = sqlx::query_scalar(
        "SELECT c.table_name FROM information_schema.columns c \
          WHERE c.table_schema = 'public' AND c.column_name = 'tenant_id' \
            AND c.table_name <> 'tenant_erase' \
            AND NOT (c.table_name = ANY (agent_tenant_tables())) ORDER BY 1",
    )
    .fetch_all(&e.owner)
    .await
    .unwrap();
    assert!(
        missing.is_empty(),
        "tenant tables the purge does not erase: {missing:?}"
    );
}

#[tokio::test]
async fn agent_tenant_purge_deletes_recovery_rows_through_the_owner_definer() {
    let e = common::env_with(|_| {}).await;
    insert_tenant(&e.owner, A, "Recovery A").await;
    insert_tenant(&e.owner, B, "Recovery B").await;
    for tenant in [A, B] {
        sqlx::query(
            "INSERT INTO legacy_unbackfilled_provider_slot_recovery (tenant_id, slot, slot_data) \
             VALUES ($1, 'embed', $2)",
        )
        .bind(tenant)
        .bind(json!({"slot": "embed", "source": "tenant"}))
        .execute(&e.owner)
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO legacy_unbackfilled_llm_use_recovery (tenant_id, \"use\", binding_data) \
             VALUES ($1, 'qualify', $2)",
        )
        .bind(tenant)
        .bind(json!({"use": "qualify"}))
        .execute(&e.owner)
        .await
        .unwrap();
    }

    let listed: Vec<String> = sqlx::query_scalar("SELECT unnest(agent_tenant_tables())")
        .fetch_all(&e.owner)
        .await
        .unwrap();
    for table in [
        "legacy_unbackfilled_provider_slot_recovery",
        "legacy_unbackfilled_llm_use_recovery",
    ] {
        assert!(
            listed.iter().any(|t| t == table),
            "{table} must be listed for tenant erasure"
        );
    }
    let direct_reads: (bool, bool) = sqlx::query_as(
        "SELECT has_table_privilege('agent_platform', 'legacy_unbackfilled_provider_slot_recovery', 'SELECT'), \
                has_table_privilege('agent_platform', 'legacy_unbackfilled_llm_use_recovery', 'SELECT')",
    )
    .fetch_one(&e.owner)
    .await
    .unwrap();
    assert_eq!(
        direct_reads,
        (false, false),
        "the recovery tables are owner-only, not runtime-readable"
    );

    // The platform role can execute the SECURITY DEFINER purge but cannot reach the recovery tables
    // directly; the deletion therefore comes from the function owner's definer path.
    let mut tx = e.state.db.begin().await.unwrap();
    sqlx::query("SET LOCAL ROLE agent_platform")
        .execute(&mut *tx)
        .await
        .unwrap();
    sqlx::query("SELECT agent_tenant_purge($1)")
        .bind(A)
        .execute(&mut *tx)
        .await
        .unwrap();
    tx.commit().await.unwrap();

    let slot_left_a: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM legacy_unbackfilled_provider_slot_recovery \
          WHERE tenant_id = $1 AND slot = 'embed'",
    )
    .bind(A)
    .fetch_one(&e.owner)
    .await
    .unwrap();
    let slot_left_b: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM legacy_unbackfilled_provider_slot_recovery \
          WHERE tenant_id = $1 AND slot = 'embed'",
    )
    .bind(B)
    .fetch_one(&e.owner)
    .await
    .unwrap();
    assert_eq!(
        slot_left_a, 0,
        "provider slot recovery kept the erased tenant's row"
    );
    assert_eq!(
        slot_left_b, 1,
        "provider slot recovery lost the sibling's row"
    );
    let binding_left_a: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM legacy_unbackfilled_llm_use_recovery \
          WHERE tenant_id = $1 AND \"use\" = 'qualify'",
    )
    .bind(A)
    .fetch_one(&e.owner)
    .await
    .unwrap();
    let binding_left_b: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM legacy_unbackfilled_llm_use_recovery \
          WHERE tenant_id = $1 AND \"use\" = 'qualify'",
    )
    .bind(B)
    .fetch_one(&e.owner)
    .await
    .unwrap();
    assert_eq!(
        binding_left_a, 0,
        "llm use recovery kept the erased tenant's row"
    );
    assert_eq!(binding_left_b, 1, "llm use recovery lost the sibling's row");
    let tenants_a: i64 = sqlx::query_scalar("SELECT count(*) FROM tenants WHERE id = $1")
        .bind(A)
        .fetch_one(&e.owner)
        .await
        .unwrap();
    let tenants_b: i64 = sqlx::query_scalar("SELECT count(*) FROM tenants WHERE id = $1")
        .bind(B)
        .fetch_one(&e.owner)
        .await
        .unwrap();
    assert_eq!(tenants_a, 0);
    assert_eq!(tenants_b, 1);
}

#[tokio::test]
async fn erasure_is_closed_without_the_allowlist() {
    let e = common::env_with(|_| {}).await;
    archived(&e.owner, A, "Erase me").await;
    let (status, body) = send(
        &e.app,
        req(
            "GET",
            &format!("/api/tenants/{A}/erase"),
            Some(&super_admin()),
            Value::Null,
        ),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
    assert_eq!(body["error"]["code"], "erase_disabled");
}

#[tokio::test]
async fn a_dry_run_reports_the_plan_and_writes_nothing() {
    let e = env_with_allowlist(&[A]).await;
    archived(&e.owner, A, "Erase me").await;
    store(&e.owner, A, "a.store").await;
    insert_user(&e.owner, "erase-a", A, "tenant_admin").await;
    let (status, plan) = send(
        &e.app,
        req(
            "GET",
            &format!("/api/tenants/{A}/erase"),
            Some(&super_admin()),
            Value::Null,
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{plan}");
    assert_eq!(plan["tenant_name"], "Erase me");
    assert_eq!(plan["status"], "archived");
    assert!(plan["plan_hash"].as_str().unwrap().starts_with("sha256:"));
    assert_eq!(plan["members"][0]["delete"], true);
    assert_eq!(plan["tables"]["knowledge_store"], 1);
    assert_eq!(plan["artifact_rows"], 0);
    assert_eq!(plan["licence_rows"], 0);
    // Nothing deleted.
    let left: i64 = sqlx::query_scalar("SELECT count(*) FROM knowledge_store WHERE tenant_id = $1")
        .bind(A)
        .fetch_one(&e.owner)
        .await
        .unwrap();
    assert_eq!(left, 1);
}

#[tokio::test]
async fn the_execute_refuses_a_wrong_name_or_a_stale_plan() {
    let e = env_with_allowlist(&[A]).await;
    archived(&e.owner, A, "Erase me").await;
    let (_, plan) = send(
        &e.app,
        req(
            "GET",
            &format!("/api/tenants/{A}/erase"),
            Some(&super_admin()),
            Value::Null,
        ),
    )
    .await;
    let hash = plan["plan_hash"].as_str().unwrap().to_string();
    let wrong =
        json!({"confirm_name": "Erase me?", "confirm_id": A.to_string(), "plan_hash": hash});
    let (status, body) = send(
        &e.app,
        req(
            "POST",
            &format!("/api/tenants/{A}/erase"),
            Some(&super_admin()),
            wrong,
        ),
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    assert_eq!(body["error"]["code"], "confirm_name_mismatch");

    // A row appears after the dry run: the plan hash no longer matches.
    store(&e.owner, A, "late.store").await;
    let stale = json!({"confirm_name": "Erase me", "confirm_id": A.to_string(), "plan_hash": hash});
    let (status, body) = send(
        &e.app,
        req(
            "POST",
            &format!("/api/tenants/{A}/erase"),
            Some(&super_admin()),
            stale,
        ),
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    assert_eq!(body["error"]["code"], "stale_plan");
}

/// A job with one published release and one `release_pack_leaf` row: the guard on that table raises on DELETE
/// (0126), so this is the shape that made the purge fail live (tenant `agent-proof`, 2026-12-01).
async fn released(db: &PgPool, tenant: Uuid) {
    let job = Uuid::new_v4();
    sqlx::query(
        "INSERT INTO jobs (tenant_id, id, key, label, pins, created_by) \
         VALUES ($1, $2, 'erase_job', 'Erase job', '[]', 'test')",
    )
    .bind(tenant)
    .bind(job)
    .execute(db)
    .await
    .unwrap();
    conv::fake_release(db, tenant, job, "[]").await;
    sqlx::query(
        "INSERT INTO release_pack_leaf (tenant_id, job_id, release_id, pin, leaf_id) \
         VALUES ($1, $2, $3, 'knowledge@1', gen_random_uuid())",
    )
    .bind(tenant)
    .bind(job)
    .bind(conv::FAKE_RELEASE)
    .execute(db)
    .await
    .unwrap();
}

#[tokio::test]
async fn the_execute_erases_one_tenant_and_leaves_its_sibling() {
    let e = env_with_allowlist(&[A]).await;
    archived(&e.owner, A, "Erase me").await;
    insert_tenant(&e.owner, B, "Keep me").await;
    store(&e.owner, A, "a.store").await;
    store(&e.owner, B, "b.store").await;
    insert_user(&e.owner, "erase-a", A, "tenant_admin").await;
    insert_user(&e.owner, "keep-b", B, "tenant_admin").await;
    released(&e.owner, A).await;
    // A signup that provisioned this workspace, with its last step still pending: the erase must terminalise it.
    let signup = Uuid::new_v4();
    sqlx::query(
        "INSERT INTO signup_approvals (id, email, name, source, intake_client, status, \
                                       approved_tenant_id, decided_at, decided_via) \
         VALUES ($1, 'erase@example.com', 'Erase A', 'web', 'agent-signup-intake', 'approved', \
                 $2, now(), 'ui')",
    )
    .bind(signup)
    .bind(A)
    .execute(&e.owner)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO signup_provisioning_steps (signup_id, step, ord, status, next_attempt_at) \
         VALUES ($1, 'invite_email', 6, 'pending', now())",
    )
    .bind(signup)
    .execute(&e.owner)
    .await
    .unwrap();

    let (_, plan) = send(
        &e.app,
        req(
            "GET",
            &format!("/api/tenants/{A}/erase"),
            Some(&super_admin()),
            Value::Null,
        ),
    )
    .await;
    let body = json!({
        "confirm_name": "Erase me",
        "confirm_id": A.to_string(),
        "plan_hash": plan["plan_hash"],
    });
    let (status, out) = send(
        &e.app,
        req(
            "POST",
            &format!("/api/tenants/{A}/erase"),
            Some(&super_admin()),
            body,
        ),
    )
    .await;
    if status != StatusCode::OK {
        // The journal carries the step's own error text; without it the generic 500 says nothing.
        let journal: Vec<(String, Option<String>)> = sqlx::query_as(
            "SELECT status, error FROM tenant_erase WHERE tenant_id = $1 ORDER BY created_at",
        )
        .bind(A)
        .fetch_all(&e.owner)
        .await
        .unwrap();
        panic!("erase failed: {out} journal={journal:?}");
    }
    assert_eq!(out["tenant_id"], A.to_string());
    let steps = out["steps"].as_array().expect("steps");
    assert!(
        steps
            .iter()
            .any(|s| s["step"] == "artifacts" && s["ok"] == true),
        "the artifact purge is a journaled step: {steps:?}"
    );
    assert!(
        steps
            .iter()
            .any(|s| s["step"] == "licences" && s["ok"] == true),
        "the licence erase is a journaled step: {steps:?}"
    );
    assert!(
        steps.iter().any(|s| s["step"] == "signup_steps"
            && s["ok"] == true
            && s["cancelled"].as_u64() == Some(1)),
        "the orphaned signup step is terminalised: {steps:?}"
    );
    let (step_status, step_code): (String, Option<String>) = sqlx::query_as(
        "SELECT status, code FROM signup_provisioning_steps \
          WHERE signup_id = $1 AND step = 'invite_email'",
    )
    .bind(signup)
    .fetch_one(&e.owner)
    .await
    .unwrap();
    assert_eq!(step_status, "skipped");
    assert_eq!(step_code.as_deref(), Some("tenant_erased"));

    let tenants: i64 = sqlx::query_scalar("SELECT count(*) FROM tenants WHERE id = $1")
        .bind(A)
        .fetch_one(&e.owner)
        .await
        .unwrap();
    assert_eq!(tenants, 0, "the tenant row is gone");
    let rows: i64 = sqlx::query_scalar("SELECT count(*) FROM knowledge_store WHERE tenant_id = $1")
        .bind(A)
        .fetch_one(&e.owner)
        .await
        .unwrap();
    assert_eq!(rows, 0, "tenant-owned rows are gone");
    let users: i64 = sqlx::query_scalar("SELECT count(*) FROM users WHERE tenant_id = $1")
        .bind(A)
        .fetch_one(&e.owner)
        .await
        .unwrap();
    assert_eq!(users, 0);
    // The guarded release history went with the tenant; the trigger that raises on DELETE did not stop it.
    let leaves: i64 =
        sqlx::query_scalar("SELECT count(*) FROM release_pack_leaf WHERE tenant_id = $1")
            .bind(A)
            .fetch_one(&e.owner)
            .await
            .unwrap();
    assert_eq!(leaves, 0);

    // The sibling is untouched.
    let sibling: i64 =
        sqlx::query_scalar("SELECT count(*) FROM knowledge_store WHERE tenant_id = $1")
            .bind(B)
            .fetch_one(&e.owner)
            .await
            .unwrap();
    assert_eq!(sibling, 1);
    let sibling_tenant: i64 = sqlx::query_scalar("SELECT count(*) FROM tenants WHERE id = $1")
        .bind(B)
        .fetch_one(&e.owner)
        .await
        .unwrap();
    assert_eq!(sibling_tenant, 1);
}

/// A failure late in the run must not erase the record of what already happened: the artifacts and the Keycloak
/// users are gone by the time the licence erase fails, and a `failed` journal with an empty step list tells an
/// operator nothing about a retry.
#[tokio::test]
async fn a_failed_step_still_journals_the_completed_steps() {
    let up = common::fakes::upstream().await;
    let artifacts = common::artifacts_fake::artifacts().await;
    common::minter::grant_shared(A, "agent", "artifact-purge-token");
    let e = common::env_with(|v| {
        v.insert("TENANT_ERASE_ALLOWLIST".into(), A.to_string());
        common::fakes::identity_env(&up, v);
        v.insert("ARTIFACTS_URL".into(), artifacts.url.clone());
    })
    .await;
    archived(&e.owner, A, "Erase me").await;
    store(&e.owner, A, "a.store").await;
    insert_user(&e.owner, "erase-a", A, "tenant_admin").await;

    let (status, plan) = send(
        &e.app,
        req(
            "GET",
            &format!("/api/tenants/{A}/erase"),
            Some(&super_admin()),
            Value::Null,
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{plan}");

    // The plan's reads succeed; only the licences execute fails, after the artifacts, strata and
    // Keycloak steps have already run.
    common::fakes::lock(&up.mock).erase_down = true;
    let (status, out) = send(
        &e.app,
        req(
            "POST",
            &format!("/api/tenants/{A}/erase"),
            Some(&super_admin()),
            json!({
                "confirm_name": "Erase me",
                "confirm_id": A.to_string(),
                "plan_hash": plan["plan_hash"],
            }),
        ),
    )
    .await;
    assert!(
        status.is_server_error(),
        "the licences erase must fail the run: {status} {out}"
    );

    let (state, steps): (String, Value) = sqlx::query_as(
        "SELECT status, steps FROM tenant_erase WHERE tenant_id = $1 ORDER BY created_at DESC LIMIT 1",
    )
    .bind(A)
    .fetch_one(&e.owner)
    .await
    .unwrap();
    assert_eq!(state, "failed");
    let steps = steps.as_array().expect("steps is an array");
    assert!(
        steps
            .iter()
            .any(|s| s["step"] == "artifacts" && s["ok"] == true),
        "the completed artifact step survives the failure: {steps:?}"
    );
    assert!(
        steps
            .iter()
            .any(|s| s["step"] == "keycloak_users" && s["ok"] == true),
        "the completed Keycloak step survives the failure: {steps:?}"
    );
}

/// The licences erase refuses a tenant that is not archived, and the artifact purge's tenant token can only be
/// minted while the bundle is live — so the execute archives the licences tenant itself, right before the licence
/// records are destroyed. Without that call the chain deadlocks: `409 tenant_not_archived` (un-archived) versus
/// `404 no_bundle` (archived before the artifact mint). Found by the 2026-12-02 live proof (RV-E3).
#[tokio::test]
async fn the_execute_archives_the_licences_tenant_before_erasing_it() {
    let up = common::fakes::upstream().await;
    let artifacts = common::artifacts_fake::artifacts().await;
    common::minter::grant_shared(A, "agent", "artifact-purge-token");
    let e = common::env_with(|v| {
        v.insert("TENANT_ERASE_ALLOWLIST".into(), A.to_string());
        common::fakes::identity_env(&up, v);
        v.insert("ARTIFACTS_URL".into(), artifacts.url.clone());
    })
    .await;
    archived(&e.owner, A, "Erase me").await;
    insert_user(&e.owner, "erase-a", A, "tenant_admin").await;
    released(&e.owner, A).await;
    let live = vec!["lic-1".to_string(), "lic-2".to_string()];
    common::fakes::lock(&up.mock).licence_ids = live.clone();

    let (status, plan) = send(
        &e.app,
        req(
            "GET",
            &format!("/api/tenants/{A}/erase"),
            Some(&super_admin()),
            Value::Null,
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{plan}");

    let (status, out) = send(
        &e.app,
        req(
            "POST",
            &format!("/api/tenants/{A}/erase"),
            Some(&super_admin()),
            json!({
                "confirm_name": "Erase me",
                "confirm_id": A.to_string(),
                "plan_hash": plan["plan_hash"],
            }),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{out}");
    let mock = common::fakes::lock(&up.mock);
    assert_eq!(
        mock.archive_calls,
        vec![A.to_string()],
        "the execute archives the licences tenant exactly once"
    );
    assert_eq!(
        mock.revoked, live,
        "the execute revokes every live licence before erasing the records"
    );
    assert_eq!(
        mock.erase_executed, 1,
        "and then erases the licence records"
    );
}

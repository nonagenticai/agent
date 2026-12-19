//! Release lifecycle UX (migration 0286): withdrawing an approved-but-not-applied release and previewing the
//! conflicts a template-upgrade adoption would raise before cutting.
//!
//! - `POST /api/jobs/{job}/releases/{id}/withdraw` — `release_manager`: only an `approved` release moves to
//!   `withdrawn`; `current`, `applied_earlier` and `withdrawn` are 409 with their codes; the audit records
//!   `release.withdrawn`; the list, waiting status and readiness omit it and apply refuses `release_withdrawn`.
//! - `POST /api/jobs/{job}/releases/preview-conflicts` `{adopt_pins}` — any member: the read-only `ConflictPreview`
//!   of the conflicts the cut would raise against working refinements, with no release, conflict, audit or compile
//!   cache row written.
use crate::b5::support as b5_support;
use crate::common;

use axum::http::StatusCode;
use common::design_contract::{self, ContractJob};
use common::{TestEnv, get, insert_user, json as req, person, send};
use serde_json::{Value, json};

/// Every role in the contract tenant.
const ADMIN: &str = "u-release-ux-admin";

/// A complete selection of the seed options: compiles with no violation.
fn sel() -> Value {
    json!({
        "profile": "retail_ecommerce",
        "industry": "retail",
        "departments": ["industry_dept/retail/customer_service"],
        "areas": ["order-support"],
        "dimensions": {"channel": ["chat"]}, "region": "eu",
    })
}

fn uri(f: &ContractJob, tail: &str) -> String {
    format!("/api/jobs/{}/{tail}", f.job.job_key)
}

fn code(b: &Value) -> &str {
    b["error"]["code"].as_str().unwrap_or("")
}

async fn new_tenant_admin(e: &TestEnv, f: &ContractJob) -> String {
    insert_user(&e.owner, ADMIN, f.tenant, "tenant_admin").await;
    person(ADMIN, &[])
}

/// Save [`sel`]; returns the new `selection_updated_at`.
async fn put_target(e: &TestEnv, f: &ContractJob, tok: &str) -> Value {
    let body = json!({"selection": sel(), "expected_updated_at": null});
    let (s, b) = send(&e.app, req("PUT", &uri(f, "target"), Some(tok), body)).await;
    assert_eq!(s, StatusCode::OK, "{b}");
    b["selection_updated_at"].clone()
}

/// A fresh B2 job (the offering template) and a `tenant_admin` token.
async fn setup_b2() -> (TestEnv, ContractJob, String) {
    let e = common::env().await;
    let f = design_contract::new_job(&e).await;
    let tok = new_tenant_admin(&e, &f).await;
    (e, f, tok)
}

/// A fresh B5 job (the offering + authored B5 content, context spaces and procedures) and a `tenant_admin` token.
async fn setup_b5() -> (TestEnv, ContractJob, String) {
    let e = common::env().await;
    let f = b5_support::new_job(&e).await;
    let tok = new_tenant_admin(&e, &f).await;
    (e, f, tok)
}

/// Approve (cut); the route queues the cut and [`design_contract::approve_cut`] drives it to its terminal state.
async fn cut(
    e: &TestEnv,
    f: &ContractJob,
    tok: &str,
    at: &Value,
    apply: bool,
) -> (StatusCode, Value) {
    design_contract::approve_cut(
        &e.app,
        f,
        tok,
        json!({"apply": apply, "selection_seen_at": at}),
    )
    .await
}

async fn withdraw(e: &TestEnv, f: &ContractJob, tok: &str, id: &str) -> (StatusCode, Value) {
    let path = uri(f, &format!("releases/{id}/withdraw"));
    send(&e.app, req("POST", &path, Some(tok), json!({}))).await
}

async fn apply(e: &TestEnv, f: &ContractJob, tok: &str, id: &str) -> (StatusCode, Value) {
    let path = uri(f, &format!("releases/{id}/apply"));
    send(&e.app, req("POST", &path, Some(tok), json!({}))).await
}

async fn state_of(e: &TestEnv, f: &ContractJob, id: &str) -> String {
    sqlx::query_scalar("SELECT state FROM job_release WHERE job_id = $1 AND release_id = $2")
        .bind(f.job.job_id)
        .bind(id)
        .fetch_one(&e.owner)
        .await
        .unwrap()
}

async fn count(e: &TestEnv, sql: &'static str, f: &ContractJob) -> i64 {
    sqlx::query_scalar(sql)
        .bind(f.job.job_id)
        .fetch_one(&e.owner)
        .await
        .unwrap()
}

#[tokio::test]
async fn withdraw_approved_release_hides_it_and_refuses_apply() {
    let (e, f, tok) = setup_b2().await;
    let at = put_target(&e, &f, &tok).await;
    let (s, b) = cut(&e, &f, &tok, &at, false).await;
    assert_eq!(s, StatusCode::CREATED, "{b}");
    let id = b["release"]["id"].as_str().expect("release id").to_string();
    assert_eq!(state_of(&e, &f, &id).await, "approved");

    let (s, b) = withdraw(&e, &f, &tok, &id).await;
    assert_eq!(s, StatusCode::OK, "{b}");
    assert_eq!(b["release"]["id"], id.as_str(), "{b}");
    assert_eq!(b["release"]["state"], "withdrawn", "{b}");
    assert_eq!(state_of(&e, &f, &id).await, "withdrawn");

    // audit: one release.withdrawn event naming the release
    let audits: Vec<Value> = sqlx::query_scalar(
        "SELECT details FROM audit_event WHERE job = $1 AND action = 'release.withdrawn' ORDER BY id",
    )
    .bind(f.job.job_key.as_str())
    .fetch_all(&e.owner)
    .await
    .unwrap();
    assert_eq!(audits.len(), 1, "{audits:?}");
    assert_eq!(audits[0]["release_id"], id.as_str());

    // releaseList omits it, status no longer reports it waiting, readiness does not check it
    let (s, list) = send(&e.app, get(&uri(&f, "releases"), Some(&tok))).await;
    assert_eq!(s, StatusCode::OK, "{list}");
    assert!(
        !list["items"]
            .as_array()
            .expect("items")
            .iter()
            .any(|r| r["id"] == id.as_str()),
        "withdrawn release is not listed: {list}"
    );
    let (s, status) = send(&e.app, get(&uri(&f, "releases/status"), Some(&tok))).await;
    assert_eq!(s, StatusCode::OK, "{status}");
    assert!(status["approved_waiting"].is_null(), "{status}");

    // applying it is refused with a clear code; withdrawing it again too
    let (s, b) = apply(&e, &f, &tok, &id).await;
    assert_eq!(s, StatusCode::CONFLICT, "{b}");
    assert_eq!(code(&b), "release_withdrawn", "{b}");
    let (s, b) = withdraw(&e, &f, &tok, &id).await;
    assert_eq!(s, StatusCode::CONFLICT, "{b}");
    assert_eq!(code(&b), "release_withdrawn", "{b}");

    // a new cut of the same draft is a new release, not the withdrawn row
    let (s, b) = cut(&e, &f, &tok, &at, false).await;
    assert_eq!(s, StatusCode::CREATED, "{b}");
    assert_eq!(b["created"], true, "{b}");
    let again = b["release"]["id"].as_str().expect("release id");
    assert_ne!(again, id, "{b}");
    assert_eq!(state_of(&e, &f, again).await, "approved");
    let (s, list) = send(&e.app, get(&uri(&f, "releases"), Some(&tok))).await;
    assert_eq!(s, StatusCode::OK, "{list}");
    let ids: Vec<&str> = list["items"]
        .as_array()
        .expect("items")
        .iter()
        .filter_map(|r| r["id"].as_str())
        .collect();
    assert_eq!(ids, [again], "only the new release is listed: {list}");
}

#[tokio::test]
async fn withdraw_refuses_current_and_applied_earlier() {
    let (e, f, tok) = setup_b2().await;
    let at = put_target(&e, &f, &tok).await;
    let (s, b) = cut(&e, &f, &tok, &at, false).await;
    assert_eq!(s, StatusCode::CREATED, "{b}");
    let id = b["release"]["id"].as_str().expect("release id").to_string();

    // a live release cannot be withdrawn (roll back instead)
    sqlx::query(
        "UPDATE job_release SET state = 'current', released_by = $3, released_at = now() \
          WHERE job_id = $1 AND release_id = $2",
    )
    .bind(f.job.job_id)
    .bind(&id)
    .bind(ADMIN)
    .execute(&e.owner)
    .await
    .unwrap();
    sqlx::query("UPDATE jobs SET current_release_id = $2 WHERE id = $1")
        .bind(f.job.job_id)
        .bind(&id)
        .execute(&e.owner)
        .await
        .unwrap();
    let (s, b) = withdraw(&e, &f, &tok, &id).await;
    assert_eq!(s, StatusCode::CONFLICT, "{b}");
    assert_eq!(code(&b), "release_current", "{b}");
    assert_eq!(state_of(&e, &f, &id).await, "current");

    // an applied-earlier release was already applied and cannot be withdrawn either
    sqlx::query(
        "UPDATE job_release SET state = 'applied_earlier' WHERE job_id = $1 AND release_id = $2",
    )
    .bind(f.job.job_id)
    .bind(&id)
    .execute(&e.owner)
    .await
    .unwrap();
    let (s, b) = withdraw(&e, &f, &tok, &id).await;
    assert_eq!(s, StatusCode::CONFLICT, "{b}");
    assert_eq!(code(&b), "release_applied", "{b}");
    assert_eq!(state_of(&e, &f, &id).await, "applied_earlier");

    // no failed withdraw is audited
    let refused: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM audit_event WHERE job = $1 AND action = 'release.withdrawn'",
    )
    .bind(f.job.job_key.as_str())
    .fetch_one(&e.owner)
    .await
    .unwrap();
    assert_eq!(refused, 0);
}

#[derive(Debug, PartialEq, Eq)]
struct Counts {
    releases: i64,
    conflicts: i64,
    ledger: i64,
    audits: i64,
    cache: i64,
}

/// A base context space key of the draft bundle that can be hidden (not `required: true`).
async fn base_space(e: &TestEnv, f: &ContractJob, tok: &str) -> String {
    let (s, b) = send(&e.app, get(&uri(f, "context_space"), Some(tok))).await;
    assert_eq!(s, StatusCode::OK, "{b}");
    b["base"]
        .as_array()
        .expect("base")
        .iter()
        .find(|i| i["required"] != json!(true))
        .and_then(|i| i["key"].as_str())
        .expect("a base context space")
        .to_string()
}

async fn counts(e: &TestEnv, f: &ContractJob) -> Counts {
    Counts {
        releases: count(e, "SELECT count(*) FROM job_release WHERE job_id = $1", f).await,
        conflicts: count(
            e,
            "SELECT count(*) FROM release_conflict WHERE job_id = $1",
            f,
        )
        .await,
        ledger: count(e, "SELECT count(*) FROM draft_ledger WHERE job_id = $1", f).await,
        audits: sqlx::query_scalar("SELECT count(*) FROM audit_event WHERE job = $1")
            .bind(f.job.job_key.as_str())
            .fetch_one(&e.owner)
            .await
            .unwrap(),
        cache: sqlx::query_scalar("SELECT count(*) FROM release_compile_cache")
            .fetch_one(&e.owner)
            .await
            .unwrap(),
    }
}

#[tokio::test]
async fn preview_conflicts_projects_upgrade_conflicts_and_writes_nothing() {
    let (e, f, tok) = setup_b5().await;
    let at = put_target(&e, &f, &tok).await;
    let space = base_space(&e, &f, &tok).await;

    // the tenant refines a base context space (an override with its old base hash)
    let path = uri(&f, &format!("context-spaces/{space}"));
    let (s, b) = send(
        &e.app,
        req("PUT", &path, Some(&tok), json!({"label": "Mine"})),
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{b}");

    // R1 is cut (approved, not applied)
    let (s, b) = cut(&e, &f, &tok, &at, false).await;
    assert_eq!(s, StatusCode::CREATED, "{b}");

    // a newer tag of the selected department drops the space from its base
    let pins: Value = sqlx::query_scalar("SELECT pins FROM jobs WHERE id = $1")
        .bind(f.job.job_id)
        .fetch_one(&e.owner)
        .await
        .unwrap();
    let pin = pins
        .as_array()
        .expect("jobs.pins")
        .iter()
        .find(|p| {
            p["layer"]
                .as_str()
                .is_some_and(|l| l.starts_with("industry_dept/"))
        })
        .expect("a department pin");
    let head = pin["layer"].as_str().expect("layer").to_string();
    let pinned = pin["version"].as_i64().expect("version") as i32;
    let (latest, content_hash, stack): (i32, String, Value) = sqlx::query_as(
        "SELECT version, content_hash, stack FROM layer_tag \
          WHERE family = $1 AND NOT provisional ORDER BY version DESC LIMIT 1",
    )
    .bind(&head)
    .fetch_one(&e.owner)
    .await
    .unwrap();
    assert!(latest >= pinned, "{head}: job v{pinned}, latest v{latest}");
    let carries: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM layer_tag_row t JOIN layer_row r ON r.id = t.row_id \
           JOIN layer l ON l.id = r.layer_id \
          WHERE t.family = $1 AND t.version = $2 AND l.key = $1 \
            AND r.kind = 'context_space' AND r.key = $3 AND r.is_current",
    )
    .bind(&head)
    .bind(latest)
    .bind(&space)
    .fetch_one(&e.owner)
    .await
    .unwrap();
    assert_eq!(carries, 1, "the department tag carries {space}");
    let newer = latest + 1;
    let mut tx = e.owner.begin().await.unwrap();
    sqlx::query(
        "INSERT INTO layer_tag (family, version, content_hash, note, provisional, stack, tagged_by) \
         VALUES ($1, $2, $3, 'preview test', false, $4, 'test')",
    )
    .bind(&head)
    .bind(newer)
    .bind(&content_hash)
    .bind(&stack)
    .execute(&mut *tx)
    .await
    .unwrap();
    let copied = sqlx::query(
        "INSERT INTO layer_tag_row (family, version, row_id) \
         SELECT t.family, $2, t.row_id FROM layer_tag_row t \
           JOIN layer_row r ON r.id = t.row_id JOIN layer l ON l.id = r.layer_id \
          WHERE t.family = $1 AND t.version = $3 \
            AND NOT (l.key = $1 AND r.kind = 'context_space' AND r.key = $4 AND r.is_current)",
    )
    .bind(&head)
    .bind(newer)
    .bind(latest)
    .bind(&space)
    .execute(&mut *tx)
    .await
    .unwrap();
    assert!(
        copied.rows_affected() > 0,
        "the new tag carries the remaining rows"
    );
    tx.commit().await.unwrap();

    let before = counts(&e, &f).await;
    let path = uri(&f, "releases/preview-conflicts");
    let (s, b) = send(
        &e.app,
        req("POST", &path, Some(&tok), json!({"adopt_pins": [head]})),
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{b}");
    assert_eq!(b["adopt_pins"], json!([head]), "{b}");
    assert_eq!(b["blocks"], json!([]), "{b}");
    assert!(
        b["pins"]
            .as_array()
            .expect("pins")
            .iter()
            .any(|p| p["layer"] == head.as_str() && p["version"] == json!(newer)),
        "the preview compiles with the adopted pin: {b}"
    );
    let conflicts = b["conflicts"].as_array().expect("conflicts");
    let c = conflicts
        .iter()
        .find(|c| c["kind"] == "base_removed" && c["key"] == space)
        .unwrap_or_else(|| panic!("base_removed for {space}: {b}"));
    assert_eq!(c["object"], "context_space", "{c}");
    assert_eq!(c["tenant_row"], "override", "{c}");
    assert!(c["base_before"].is_object(), "{c}");
    assert!(c["base_after"].is_null(), "{c}");
    assert_eq!(c["cause"]["kind"], "template_upgrade", "{c}");
    assert_eq!(c["cause"]["layer"], head.as_str(), "{c}");
    assert_eq!(c["cause"]["from"], format!("v{pinned}"), "{c}");
    assert_eq!(c["cause"]["to"], format!("v{newer}"), "{c}");

    // no adopt selection: nothing to raise, still read-only
    let (s, b) = send(
        &e.app,
        req("POST", &path, Some(&tok), json!({"adopt_pins": []})),
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{b}");
    assert_eq!(b["conflicts"], json!([]), "{b}");

    // an unknown layer is refused exactly as the cut refuses it
    let (s, b) = send(
        &e.app,
        req(
            "POST",
            &path,
            Some(&tok),
            json!({"adopt_pins": ["industry/utilities"]}),
        ),
    )
    .await;
    assert_eq!(s, StatusCode::UNPROCESSABLE_ENTITY, "{b}");
    assert_eq!(code(&b), "unknown_layer", "{b}");

    // the preview wrote no release, conflict, draft or audit row, and no compile cache entry
    assert_eq!(counts(&e, &f).await, before, "preview must be read-only");
    assert_eq!(before.releases, 1);
    assert_eq!(before.conflicts, 0);
}

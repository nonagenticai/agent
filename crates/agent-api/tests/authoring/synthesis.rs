//! Slice S4 tests: ja-reuse.1, ja-write.1.
use std::sync::{Arc, Mutex};

use crate::common;
use crate::common::design_contract;
use crate::common::platform::{DEPARTMENT_LAYER, INDUSTRY_LAYER};
use crate::common::{TestEnv, insert_tenant, insert_user, json as req, person, send, super_admin};

use agent_api::auth::{Caller, RoleSet, TenantStatus};
use agent_api::authoring::store;
use agent_api::authoring::synthesis::draft_proposal;
use agent_api::authoring::types::{
    AuthoringProposal, SOURCE_PLATFORM_DEFAULT, SOURCE_TENANT_EVIDENCE,
};
use agent_api::tenancy::{TenantCtx, begin_scoped};
use axum::Json;
use axum::Router;
use axum::extract::State;
use axum::http::StatusCode;
use axum::routing::post;
use base64::Engine as _;
use serde_json::{Value, json};
use uuid::Uuid;

async fn sa(e: &TestEnv, method: &str, uri: &str, body: Value) -> (StatusCode, Value) {
    send(&e.app, req(method, uri, Some(&super_admin()), body)).await
}

/// Add one row to the layer head `layer_key` (a duplicate add is tolerated).
async fn add_row(e: &TestEnv, layer_key: &str, kind: &str, key: &str, fields: Value) {
    let id: String = sqlx::query_scalar("SELECT id::text FROM layer WHERE key = $1")
        .bind(layer_key)
        .fetch_one(&e.owner)
        .await
        .unwrap();
    let (s, b) = sa(
        e,
        "POST",
        &format!("/api/layers/{id}/rows"),
        json!({"kind": kind, "key": key, "op": "add", "fields": fields}),
    )
    .await;
    let dup = s == StatusCode::CONFLICT && b["error"]["code"] == "duplicate_add";
    assert!(s == StatusCode::CREATED || dup, "add {kind} {key}: {s} {b}");
}

/// Publish the next tag of `layer` (nothing to tag is tolerated).
async fn tag(e: &TestEnv, layer: &str) {
    let (s, b) = sa(
        e,
        "POST",
        &format!("/api/platform/templates/{}/tags", layer.replace('/', ".")),
        json!({}),
    )
    .await;
    let nothing = s == StatusCode::CONFLICT && b["error"]["code"] == "nothing_to_tag";
    assert!(s == StatusCode::CREATED || nothing, "tag {layer}: {s} {b}");
}

fn tenant_ctx(tenant: Uuid, sub: &str) -> TenantCtx {
    let caller = Caller {
        sub: sub.to_string(),
        actor: sub.to_string(),
        home: None,
        super_admin: false,
        session: "s-test".to_string(),
        verified_email: None,
    };
    TenantCtx::new(
        tenant,
        TenantStatus::Active,
        RoleSet::ALL,
        None,
        caller,
        false,
    )
}

/// ja-reuse.1: platform material for the chosen department is read from the layer tree and pack cache, not
/// invented; every suggestion is marked platform default or tenant evidence; nothing is written to the job tables.
///
/// With no tenant generator provider bound, slice S3's classifier answers Conflict/Unavailable or an empty list;
/// synthesis falls back to the tenant profile's industry and department (the documented profile fallback path).
#[tokio::test]
async fn ja_reuse_1_platform_material_from_department() {
    let e = common::env().await;

    // Seed platform knowledge kinds and a pack reference on the retail customer-service department, then tag it.
    add_row(
        &e,
        "base",
        "journey_stage",
        "support",
        json!({"label": "Support", "order": 1}),
    )
    .await;
    add_row(
        &e,
        "base",
        "journey_stage",
        "exit",
        json!({"label": "Exit", "order": 2}),
    )
    .await;
    for (key, label, required) in [
        ("support|policy.returns", "Returns policy", true),
        ("support|policy.warranty", "Warranty policy", false),
        ("exit|policy.privacy", "Privacy policy", false),
    ] {
        add_row(
            &e,
            DEPARTMENT_LAYER,
            "stage_knowledge_kind",
            key,
            json!({"label": label, "store_key": "faq-policies", "required": required}),
        )
        .await;
    }
    add_row(
        &e,
        DEPARTMENT_LAYER,
        "knowledge_pack",
        "support|policy.returns|care_pack",
        json!({"version": 1}),
    )
    .await;
    tag(&e, "base").await;
    tag(&e, INDUSTRY_LAYER).await;
    tag(&e, DEPARTMENT_LAYER).await;

    // The tenant, a tenant_admin and the company profile.
    let tenant = Uuid::new_v4();
    insert_tenant(&e.owner, tenant, &format!("S4 reuse {tenant}")).await;
    insert_user(&e.owner, "u-admin", tenant, "tenant_admin").await;
    sqlx::query(
        "UPDATE tenants SET industry = $2, departments = $3, region = $4, languages = $5 WHERE id = $1",
    )
    .bind(tenant)
    .bind("retail")
    .bind(vec![DEPARTMENT_LAYER.to_string()])
    .bind(Option::<String>::None)
    .bind(vec!["en".to_string()])
    .execute(&e.owner)
    .await
    .unwrap();

    // The tenant's observed platform-pack cache: one published (pinnable) and one draft (not pinnable).
    for (key, state) in [("care_pack", "published"), ("draft_pack", "draft")] {
        sqlx::query(
            "INSERT INTO platform_pack (tenant_id, pack_key, version, root_id, published_at, listed, state) \
             VALUES ($1, $2, 1, $3, now(), true, $4)",
        )
        .bind(tenant)
        .bind(key)
        .bind(Uuid::new_v4())
        .bind(state)
        .execute(&e.owner)
        .await
        .unwrap();
    }

    let session = {
        let mut tx = begin_scoped(&e.state.db, tenant).await.unwrap();
        let s = store::insert_session(&mut tx, "u-admin", "s4 reuse", "create")
            .await
            .unwrap();
        tx.commit().await.unwrap();
        s
    };
    let t = tenant_ctx(tenant, "u-admin");
    let proposal: AuthoringProposal = draft_proposal(
        &e.state.db,
        &e.state,
        &t,
        &session,
        "We run a retail customer service desk",
        &[],
        None,
    )
    .await
    .expect("a proposal is drafted");

    assert_eq!(proposal.kind, "create_job");
    assert_eq!(proposal.area, "jobs");
    assert_eq!(proposal.page, "J1");
    assert_eq!(proposal.state, "open");
    assert!(proposal.job_id.is_none(), "no job exists before accept");
    assert!(
        proposal.open_question_ids.is_empty(),
        "{:?}",
        proposal.open_question_ids
    );
    assert!(
        proposal.waived_question_ids.is_empty(),
        "{:?}",
        proposal.waived_question_ids
    );

    let selection = &proposal.payload["selection"];
    assert_eq!(selection["industry"], json!("retail"), "{selection}");
    assert_eq!(selection["departments"], json!([DEPARTMENT_LAYER]));
    assert_eq!(selection["profile"], json!("retail_ecommerce"));
    assert_eq!(
        proposal.payload["waived_question_ids"],
        json!([]),
        "no question was waived"
    );

    let suggestions = proposal.payload["suggestions"]
        .as_array()
        .expect("suggestions array");
    assert!(!suggestions.is_empty());
    for s in suggestions {
        let src = s["source"].as_str().unwrap_or("");
        assert!(
            src == SOURCE_PLATFORM_DEFAULT || src == SOURCE_TENANT_EVIDENCE,
            "every suggestion carries a valid source: {s}"
        );
        assert!(s["field"].is_string(), "{s}");
        assert!(s["evidence"].is_array(), "{s}");
    }

    // The department's folded required kinds: the real kinds with their required flag and template pack pin.
    let find_kind = |field: &str| {
        suggestions
            .iter()
            .find(|s| s["field"] == json!(field))
            .cloned()
            .unwrap_or_else(|| panic!("no suggestion for {field}: {suggestions:?}"))
    };
    let returns = find_kind("knowledge_kind.support.policy.returns");
    assert_eq!(returns["value"]["required"], json!(true), "{returns}");
    assert_eq!(
        returns["value"]["packs"],
        json!(["care_pack@1"]),
        "{returns}"
    );
    let warranty = find_kind("knowledge_kind.support.policy.warranty");
    assert_eq!(warranty["value"]["required"], json!(false), "{warranty}");
    assert_eq!(warranty["value"]["packs"], json!([]), "{warranty}");
    let privacy = find_kind("knowledge_kind.exit.policy.privacy");
    assert_eq!(privacy["value"]["required"], json!(false), "{privacy}");
    assert!(
        returns["evidence"]
            .as_array()
            .unwrap()
            .iter()
            .any(|ev| ev["kind"] == json!("knowledge_kind")
                && ev["quote"] == json!("support|policy.returns")),
        "{returns}"
    );

    // The tenant's pinnable published packs: care_pack@1 is offered, draft_pack@1 is not.
    let packs: Vec<&Value> = suggestions
        .iter()
        .filter(|s| {
            s["field"]
                .as_str()
                .is_some_and(|f| f.starts_with("platform_pack."))
        })
        .collect();
    assert!(
        packs
            .iter()
            .any(|s| s["value"]["pin"] == json!("care_pack@1")),
        "{packs:?}"
    );
    assert!(
        !packs
            .iter()
            .any(|s| s["value"]["pin"] == json!("draft_pack@1")),
        "a draft pack is not pinnable: {packs:?}"
    );

    // The selection fields themselves are suggestions too.
    assert!(
        suggestions
            .iter()
            .any(|s| s["field"] == json!("selection.industry")),
        "{suggestions:?}"
    );
    assert!(
        suggestions
            .iter()
            .any(|s| s["field"] == json!("selection.departments")),
        "{suggestions:?}"
    );

    // Nothing was written to the design tables: the assistant only wrote authoring_proposal.
    for (table, sql) in [
        ("jobs", "SELECT count(*) FROM jobs WHERE tenant_id = $1"),
        (
            "job_target",
            "SELECT count(*) FROM job_target WHERE tenant_id = $1",
        ),
        (
            "job_knowledge_kind",
            "SELECT count(*) FROM job_knowledge_kind WHERE tenant_id = $1",
        ),
    ] {
        let n: i64 = sqlx::query_scalar(sql)
            .bind(tenant)
            .fetch_one(&e.owner)
            .await
            .unwrap();
        assert_eq!(n, 0, "{table} was written before accept");
    }
}

/// ja-write.1: accepting a selection proposal calls the ordinary handler core once, producing exactly one
/// `job.draft_change` audit row (area selection, page J14) and advancing `draft_rev` by exactly one; a second
/// accept is refused `proposal_not_open` and writes nothing.
#[tokio::test]
async fn ja_write_1_accept_selection_writes_once_audited() {
    let e = common::env().await;
    let f = design_contract::new_job(&e).await;
    insert_user(&e.owner, "u-admin", f.tenant, "tenant_admin").await;
    let tok = person("u-admin", &[]);

    let changed = json!({
        "profile": "retail_ecommerce",
        "industry": "retail",
        "departments": ["industry_dept/retail/customer_service"],
        "areas": ["order-support"],
        "dimensions": {"channel": ["chat"]},
        "region": "eu",
    });
    let session_id: Uuid = sqlx::query_scalar(
        "INSERT INTO authoring_session (tenant_id, created_by, title, scope) \
         VALUES ($1, 'u-admin', 's4 write', 'create') RETURNING id",
    )
    .bind(f.tenant)
    .fetch_one(&e.owner)
    .await
    .unwrap();
    let proposal_id: Uuid = sqlx::query_scalar(
        "INSERT INTO authoring_proposal \
            (tenant_id, session_id, job_id, kind, area, page, target_kind, payload) \
         VALUES ($1, $2, $3, 'selection', 'selection', 'J14', 'selection', $4) RETURNING id",
    )
    .bind(f.tenant)
    .bind(session_id)
    .bind(f.job.job_id)
    .bind(json!({"selection": changed.clone()}))
    .fetch_one(&e.owner)
    .await
    .unwrap();

    let rev_before: i64 = sqlx::query_scalar("SELECT draft_rev FROM jobs WHERE id = $1")
        .bind(f.job.job_id)
        .fetch_one(&e.owner)
        .await
        .unwrap();
    let audit_before: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM audit_event \
          WHERE tenant_id = $1 AND action = 'job.draft_change' AND job = $2",
    )
    .bind(f.tenant)
    .bind(&f.job.job_key)
    .fetch_one(&e.owner)
    .await
    .unwrap();
    let ledger_before: i64 =
        sqlx::query_scalar("SELECT count(*) FROM draft_ledger WHERE job_id = $1")
            .bind(f.job.job_id)
            .fetch_one(&e.owner)
            .await
            .unwrap();

    let accept_uri = format!("/api/authoring/proposals/{proposal_id}/accept");
    let (s, b) = send(&e.app, req("POST", &accept_uri, Some(&tok), json!({}))).await;
    assert_eq!(s, StatusCode::OK, "{b}");
    assert_eq!(b["proposal"]["id"], json!(proposal_id), "{b}");
    assert_eq!(b["proposal"]["state"], json!("accepted"), "{b}");
    assert_eq!(b["proposal"]["accepted_by"], json!("u-admin"), "{b}");
    assert_eq!(b["proposal"]["open_question_ids"], json!([]), "{b}");
    assert_eq!(b["proposal"]["waived_question_ids"], json!([]), "{b}");
    let ledger_id = b["draft_ledger_id"]
        .as_i64()
        .expect("draft_ledger_id is the saved ledger row id");
    assert_eq!(b["proposal"]["ledger_id"], json!(ledger_id), "{b}");
    assert_eq!(b["draft_rev"], json!(rev_before + 1), "{b}");

    let rev_after: i64 = sqlx::query_scalar("SELECT draft_rev FROM jobs WHERE id = $1")
        .bind(f.job.job_id)
        .fetch_one(&e.owner)
        .await
        .unwrap();
    assert_eq!(rev_after, rev_before + 1, "draft_rev advanced once");

    let stored: Value = sqlx::query_scalar("SELECT selection FROM job_target WHERE job_id = $1")
        .bind(f.job.job_id)
        .fetch_one(&e.owner)
        .await
        .unwrap();
    assert_eq!(stored, changed, "the selection proposal was saved");
    assert_eq!(
        stored["areas"],
        json!(["order-support"]),
        "the proposal's areas landed: {stored}"
    );
    assert_eq!(
        stored["dimensions"]["channel"],
        json!(["chat"]),
        "the proposal's channel landed: {stored}"
    );

    // exactly one design ledger row for the accepted selection, addressed by the response id
    let ledger_after: i64 =
        sqlx::query_scalar("SELECT count(*) FROM draft_ledger WHERE job_id = $1")
            .bind(f.job.job_id)
            .fetch_one(&e.owner)
            .await
            .unwrap();
    assert_eq!(
        ledger_after,
        ledger_before + 1,
        "exactly one design ledger row for the accepted selection"
    );
    let (l_job, l_kind, l_area, l_page, l_key): (Uuid, String, String, String, String) =
        sqlx::query_as("SELECT job_id, kind, area, page, key FROM draft_ledger WHERE id = $1")
            .bind(ledger_id)
            .fetch_one(&e.owner)
            .await
            .unwrap();
    assert_eq!(l_job, f.job.job_id);
    assert_eq!(
        (
            l_kind.as_str(),
            l_area.as_str(),
            l_page.as_str(),
            l_key.as_str()
        ),
        ("selection", "selection", "J14", "selection")
    );

    let audit_after: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM audit_event \
          WHERE tenant_id = $1 AND action = 'job.draft_change' AND job = $2",
    )
    .bind(f.tenant)
    .bind(&f.job.job_key)
    .fetch_one(&e.owner)
    .await
    .unwrap();
    assert_eq!(audit_after, audit_before + 1, "exactly one audit row");
    let (resource_type, details): (String, Value) = sqlx::query_as::<_, (String, Value)>(
        "SELECT resource_type, details FROM audit_event \
          WHERE tenant_id = $1 AND action = 'job.draft_change' AND job = $2 \
          ORDER BY id DESC LIMIT 1",
    )
    .bind(f.tenant)
    .bind(&f.job.job_key)
    .fetch_one(&e.owner)
    .await
    .unwrap();
    assert_eq!(resource_type, "selection");
    assert_eq!(details["kind"], json!("selection"), "{details}");
    assert_eq!(details["page"], json!("J14"), "{details}");

    // A second accept is refused proposal_not_open and writes nothing.
    let (s, b) = send(&e.app, req("POST", &accept_uri, Some(&tok), json!({}))).await;
    assert_eq!(s, StatusCode::CONFLICT, "{b}");
    assert_eq!(b["error"]["code"], json!("proposal_not_open"), "{b}");
    assert_eq!(
        sqlx::query_scalar::<_, i64>("SELECT draft_rev FROM jobs WHERE id = $1")
            .bind(f.job.job_id)
            .fetch_one(&e.owner)
            .await
            .unwrap(),
        rev_after,
        "a refused accept does not write"
    );
    assert_eq!(
        sqlx::query_scalar::<_, i64>(
            "SELECT count(*) FROM audit_event \
              WHERE tenant_id = $1 AND action = 'job.draft_change' AND job = $2",
        )
        .bind(f.tenant)
        .bind(&f.job.job_key)
        .fetch_one(&e.owner)
        .await
        .unwrap(),
        audit_after,
        "no audit row for a refused accept"
    );
    let still: Value = sqlx::query_scalar("SELECT selection FROM job_target WHERE job_id = $1")
        .bind(f.job.job_id)
        .fetch_one(&e.owner)
        .await
        .unwrap();
    assert_eq!(still, changed, "the selection is unchanged by the refusal");
    assert_eq!(
        sqlx::query_scalar::<_, i64>("SELECT count(*) FROM draft_ledger WHERE job_id = $1")
            .bind(f.job.job_id)
            .fetch_one(&e.owner)
            .await
            .unwrap(),
        ledger_after,
        "no ledger row for a refused accept"
    );
}

/// A `create_job` proposal accept creates the blank job and applies the proposal's full selection
/// (areas and `dimensions.channel` included) through the owning handler core in the same
/// transaction: exactly one draft ledger row and one `job.draft_change` audit row, `draft_rev`
/// advanced by one, the proposal accepted with that ledger id, and the returned job summary
/// consistent with the saved job.
#[tokio::test]
async fn ja_write_create_job_accept_applies_full_selection() {
    let e = common::env().await;
    let f = design_contract::new_job(&e).await;
    insert_user(&e.owner, "u-admin", f.tenant, "tenant_admin").await;
    let tok = person("u-admin", &[]);

    let selection = json!({
        "profile": "retail_ecommerce",
        "industry": "retail",
        "departments": ["industry_dept/retail/customer_service"],
        "areas": ["order-support"],
        "dimensions": {"channel": ["chat"]},
        "region": "eu",
    });
    let session_id: Uuid = sqlx::query_scalar(
        "INSERT INTO authoring_session (tenant_id, created_by, title, scope) \
         VALUES ($1, 'u-admin', 's4 create job', 'create') RETURNING id",
    )
    .bind(f.tenant)
    .fetch_one(&e.owner)
    .await
    .unwrap();
    let proposal_id: Uuid = sqlx::query_scalar(
        "INSERT INTO authoring_proposal \
            (tenant_id, session_id, job_id, kind, area, page, target_kind, payload) \
         VALUES ($1, $2, NULL, 'create_job', 'jobs', 'J1', '', $3) RETURNING id",
    )
    .bind(f.tenant)
    .bind(session_id)
    .bind(json!({
        "selection": selection.clone(),
        "key": "assistant_job",
        "label": "Assistant job",
    }))
    .fetch_one(&e.owner)
    .await
    .unwrap();

    let accept_uri = format!("/api/authoring/proposals/{proposal_id}/accept");
    let (s, b) = send(&e.app, req("POST", &accept_uri, Some(&tok), json!({}))).await;
    assert_eq!(s, StatusCode::OK, "{b}");

    assert_eq!(b["proposal"]["id"], json!(proposal_id), "{b}");
    assert_eq!(b["proposal"]["kind"], json!("create_job"), "{b}");
    assert_eq!(b["proposal"]["state"], json!("accepted"), "{b}");
    assert_eq!(b["proposal"]["accepted_by"], json!("u-admin"), "{b}");
    assert_eq!(b["proposal"]["open_question_ids"], json!([]), "{b}");
    assert_eq!(b["proposal"]["waived_question_ids"], json!([]), "{b}");
    let ledger_id = b["draft_ledger_id"]
        .as_i64()
        .expect("draft_ledger_id is the saved ledger row id");
    assert_eq!(b["proposal"]["ledger_id"], json!(ledger_id), "{b}");
    assert_eq!(
        b["draft_rev"],
        json!(1),
        "the blank job starts at draft_rev 0 and the selection write advances it by one: {b}"
    );

    let job_key = b["job"]["key"].as_str().expect("job.key").to_string();
    assert_eq!(job_key, "assistant_job", "{b}");
    assert_eq!(b["job"]["label"], json!("Assistant job"), "{b}");
    assert_eq!(b["job"]["tenant_id"], json!(f.tenant), "{b}");
    assert_eq!(b["job"]["region"], json!("eu"), "{b}");
    assert_eq!(b["job"]["template"], Value::Null, "{b}");
    assert_eq!(
        b["job"]["draft_rev"], b["draft_rev"],
        "the returned job summary carries the saved draft_rev: {b}"
    );

    let job_id: Uuid = sqlx::query_scalar("SELECT id FROM jobs WHERE tenant_id = $1 AND key = $2")
        .bind(f.tenant)
        .bind(&job_key)
        .fetch_one(&e.owner)
        .await
        .unwrap();
    let stored: Value = sqlx::query_scalar("SELECT selection FROM job_target WHERE job_id = $1")
        .bind(job_id)
        .fetch_one(&e.owner)
        .await
        .unwrap();
    assert_eq!(
        stored, selection,
        "the proposal's full selection is the job_target"
    );
    assert_eq!(
        stored["areas"],
        json!(["order-support"]),
        "the proposal's areas landed: {stored}"
    );
    assert_eq!(
        stored["dimensions"]["channel"],
        json!(["chat"]),
        "the proposal's channel landed: {stored}"
    );

    let (state, accepted_by, proposal_job, ledger): (
        String,
        Option<String>,
        Option<Uuid>,
        Option<i64>,
    ) = sqlx::query_as(
        "SELECT state, accepted_by, job_id, ledger_id FROM authoring_proposal WHERE id = $1",
    )
    .bind(proposal_id)
    .fetch_one(&e.owner)
    .await
    .unwrap();
    assert_eq!(state, "accepted");
    assert_eq!(accepted_by.as_deref(), Some("u-admin"));
    assert_eq!(proposal_job, Some(job_id));
    assert_eq!(ledger, Some(ledger_id));

    // exactly one design ledger row and one job.draft_change audit row for the new job
    let ledger_rows: i64 =
        sqlx::query_scalar("SELECT count(*) FROM draft_ledger WHERE job_id = $1")
            .bind(job_id)
            .fetch_one(&e.owner)
            .await
            .unwrap();
    assert_eq!(ledger_rows, 1, "exactly one design ledger row");
    let (l_kind, l_area, l_page, l_key): (String, String, String, String) = sqlx::query_as(
        "SELECT kind, area, page, key FROM draft_ledger WHERE id = $1 AND job_id = $2",
    )
    .bind(ledger_id)
    .bind(job_id)
    .fetch_one(&e.owner)
    .await
    .unwrap();
    assert_eq!(
        (
            l_kind.as_str(),
            l_area.as_str(),
            l_page.as_str(),
            l_key.as_str()
        ),
        ("selection", "selection", "J14", "selection")
    );
    let draft_changes: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM audit_event \
          WHERE tenant_id = $1 AND action = 'job.draft_change' AND job = $2",
    )
    .bind(f.tenant)
    .bind(&job_key)
    .fetch_one(&e.owner)
    .await
    .unwrap();
    assert_eq!(draft_changes, 1, "exactly one job.draft_change audit row");
    let details: Value = sqlx::query_scalar(
        "SELECT details FROM audit_event \
          WHERE tenant_id = $1 AND action = 'job.draft_change' AND job = $2",
    )
    .bind(f.tenant)
    .bind(&job_key)
    .fetch_one(&e.owner)
    .await
    .unwrap();
    assert_eq!(details["kind"], json!("selection"), "{details}");
    assert_eq!(details["page"], json!("J14"), "{details}");
    assert_eq!(details["ledger_id"], json!(ledger_id), "{details}");
    let db_rev: i64 = sqlx::query_scalar("SELECT draft_rev FROM jobs WHERE id = $1")
        .bind(job_id)
        .fetch_one(&e.owner)
        .await
        .unwrap();
    assert_eq!(db_rev, 1, "draft_rev advanced once");

    // the proposal is no longer open: a second accept is refused and writes nothing
    let (s, b) = send(&e.app, req("POST", &accept_uri, Some(&tok), json!({}))).await;
    assert_eq!(s, StatusCode::CONFLICT, "{b}");
    assert_eq!(b["error"]["code"], json!("proposal_not_open"), "{b}");
    assert_eq!(
        sqlx::query_scalar::<_, i64>("SELECT draft_rev FROM jobs WHERE id = $1")
            .bind(job_id)
            .fetch_one(&e.owner)
            .await
            .unwrap(),
        1,
        "a refused accept does not write"
    );
}

/// Accept is gated per proposal kind, not by tenant_admin alone: a `release_manager` accepts a
/// selection proposal while a bare member (no roles) gets 403; a `job_designer` gets 403 on a
/// `create_job` proposal, which a `tenant_admin` accepts.
#[tokio::test]
async fn ja_write_accept_role_gate_is_per_proposal_kind() {
    let e = common::env().await;
    let f = design_contract::new_job(&e).await;
    insert_user(&e.owner, "u-release", f.tenant, "release_manager").await;
    insert_user(&e.owner, "u-designer", f.tenant, "job_designer").await;
    insert_user(&e.owner, "u-plain", f.tenant, "tenant_user").await;
    insert_user(&e.owner, "u-admin", f.tenant, "tenant_admin").await;
    let release = person("u-release", &[]);
    let designer = person("u-designer", &[]);
    let plain = person("u-plain", &[]);
    let admin = person("u-admin", &[]);

    let session_id: Uuid = sqlx::query_scalar(
        "INSERT INTO authoring_session (tenant_id, created_by, title, scope) \
         VALUES ($1, 'u-admin', 's4 roles', 'create') RETURNING id",
    )
    .bind(f.tenant)
    .fetch_one(&e.owner)
    .await
    .unwrap();
    let selection = json!({
        "profile": "retail_ecommerce",
        "industry": "retail",
        "departments": ["industry_dept/retail/customer_service"],
        "areas": ["order-support"],
        "dimensions": {"channel": ["chat"]},
        "region": "eu",
    });
    let selection_proposal: Uuid = sqlx::query_scalar(
        "INSERT INTO authoring_proposal \
            (tenant_id, session_id, job_id, kind, area, page, target_kind, payload) \
         VALUES ($1, $2, $3, 'selection', 'selection', 'J14', 'selection', $4) RETURNING id",
    )
    .bind(f.tenant)
    .bind(session_id)
    .bind(f.job.job_id)
    .bind(json!({"selection": selection.clone()}))
    .fetch_one(&e.owner)
    .await
    .unwrap();
    let create_proposal: Uuid = sqlx::query_scalar(
        "INSERT INTO authoring_proposal \
            (tenant_id, session_id, job_id, kind, area, page, target_kind, payload) \
         VALUES ($1, $2, NULL, 'create_job', 'jobs', 'J1', '', $3) RETURNING id",
    )
    .bind(f.tenant)
    .bind(session_id)
    .bind(json!({
        "selection": selection.clone(),
        "key": "role_gate_job",
        "label": "Role gate job",
    }))
    .fetch_one(&e.owner)
    .await
    .unwrap();

    // a member with no accepting role is refused before the proposal is read (`missing_role: tenant_admin`,
    // the §R.1 key of the ANY_OF route)
    let sel_uri = format!("/api/authoring/proposals/{selection_proposal}/accept");
    let (s, b) = send(&e.app, req("POST", &sel_uri, Some(&plain), json!({}))).await;
    assert_eq!(s, StatusCode::FORBIDDEN, "{b}");
    assert_eq!(b["error"]["code"], json!("forbidden"), "{b}");
    assert_eq!(b["error"]["missing_role"], json!("tenant_admin"), "{b}");
    let state: String = sqlx::query_scalar("SELECT state FROM authoring_proposal WHERE id = $1")
        .bind(selection_proposal)
        .fetch_one(&e.owner)
        .await
        .unwrap();
    assert_eq!(state, "open", "a refused accept leaves the proposal open");

    // a release_manager (not tenant_admin) accepts the selection proposal
    let (s, b) = send(&e.app, req("POST", &sel_uri, Some(&release), json!({}))).await;
    assert_eq!(s, StatusCode::OK, "{b}");
    assert_eq!(b["proposal"]["state"], json!("accepted"), "{b}");
    assert_eq!(b["proposal"]["accepted_by"], json!("u-release"), "{b}");
    assert!(b["draft_ledger_id"].is_i64(), "{b}");

    // a job_designer cannot accept a create_job proposal
    let create_uri = format!("/api/authoring/proposals/{create_proposal}/accept");
    let (s, b) = send(&e.app, req("POST", &create_uri, Some(&designer), json!({}))).await;
    assert_eq!(s, StatusCode::FORBIDDEN, "{b}");
    assert_eq!(b["error"]["code"], json!("forbidden"), "{b}");
    assert_eq!(b["error"]["missing_role"], json!("tenant_admin"), "{b}");
    let jobs_created: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM jobs WHERE tenant_id = $1 AND key = 'role_gate_job'",
    )
    .bind(f.tenant)
    .fetch_one(&e.owner)
    .await
    .unwrap();
    assert_eq!(
        jobs_created, 0,
        "a refused create_job accept creates no job"
    );

    // a tenant_admin accepts the create_job proposal
    let (s, b) = send(&e.app, req("POST", &create_uri, Some(&admin), json!({}))).await;
    assert_eq!(s, StatusCode::OK, "{b}");
    assert_eq!(b["proposal"]["state"], json!("accepted"), "{b}");
    assert_eq!(b["proposal"]["accepted_by"], json!("u-admin"), "{b}");
    assert_eq!(b["job"]["key"], json!("role_gate_job"), "{b}");
    assert_eq!(b["draft_rev"], json!(1), "{b}");
}

/// A classifier answer with two valid platform pairs: retail/customer_service ranked first,
/// telecom/support ranked second.
fn two_candidate_answer() -> Value {
    json!({
        "candidates": [
            {
                "industry": "retail",
                "department": "customer_service",
                "layer_keys": ["industry/retail", "industry_dept/retail/customer_service"],
                "axis_values": [],
                "evidence": [{"kind": "layer_key", "quote": "industry_dept/retail/customer_service"}],
                "confidence": 0.9
            },
            {
                "industry": "telecom",
                "department": "support",
                "layer_keys": ["industry/telecom", "industry_dept/telecom/support"],
                "axis_values": [],
                "evidence": [
                    {"kind": "layer_key", "quote": "industry_dept/telecom/support"},
                    {"kind": "layer_key", "quote": "base"}
                ],
                "confidence": 0.7
            }
        ]
    })
}

struct CandidateFake {
    bodies: Mutex<Vec<Value>>,
}

async fn candidate_completions(
    State(fake): State<Arc<CandidateFake>>,
    Json(body): Json<Value>,
) -> Json<Value> {
    fake.bodies.lock().unwrap().push(body);
    let content = two_candidate_answer().to_string();
    Json(json!({
        "choices": [{
            "message": {"role": "assistant", "content": content},
            "finish_reason": "stop"
        }],
        "usage": {"prompt_tokens": 50, "completion_tokens": 20},
    }))
}

/// ja-reuse.1 / DESIGN §5.2(a): the admin picks the candidate; the assistant never picks silently.
/// With the classifier ranking retail/customer_service first and telecom/support second, supplying
/// telecom/support as the preferred pick drafts a proposal for telecom/support; with no preference
/// the ranked first candidate retail/customer_service is drafted.
#[tokio::test]
async fn ja_reuse_1_admin_preferred_candidate_is_chosen() {
    let fake = Arc::new(CandidateFake {
        bodies: Mutex::new(Vec::new()),
    });
    let app = Router::new()
        .route("/v1/chat/completions", post(candidate_completions))
        .with_state(fake.clone());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let base_url = format!("http://{addr}/v1");
    let port = addr.port();

    let tenant = Uuid::now_v7();
    let key = base64::engine::general_purpose::STANDARD.encode([3u8; 32]);
    let e = common::env_with(|vars| {
        vars.insert(
            "PROVIDER_SECRET_KEYS".to_string(),
            format!(r#"{{"p1":"{key}"}}"#),
        );
        vars.insert("PROVIDER_SECRET_KEY_CURRENT".to_string(), "p1".to_string());
        vars.insert(
            "CONNECTOR_PRIVATE_TARGETS".to_string(),
            json!([{"host": "127.0.0.1", "port": port, "scheme": "http", "tenants": [tenant]}])
                .to_string(),
        );
    })
    .await;
    insert_tenant(&e.owner, tenant, &format!("S4 preferred {tenant}")).await;
    insert_user(&e.owner, "u-admin", tenant, "tenant_admin").await;
    insert_user(&e.owner, "u-im", tenant, "integrations_manager").await;
    sqlx::query(
        "UPDATE tenants SET industry = 'unassigned', departments = $2, region = NULL, languages = $3 WHERE id = $1",
    )
    .bind(tenant)
    .bind(Vec::<String>::new())
    .bind(vec!["en".to_string()])
    .execute(&e.owner)
    .await
    .unwrap();

    // A second valid platform pair: industry telecom / department support (retail/customer_service
    // comes from the shared platform offering).
    let (s, b) = sa(
        &e,
        "POST",
        "/api/layers",
        json!({"scope": "industry", "industry": "telecom", "label": "Telecom"}),
    )
    .await;
    assert_eq!(s, StatusCode::CREATED, "create telecom industry layer: {b}");
    add_row(
        &e,
        "industry/telecom",
        "job_setting",
        "industry_default",
        json!({"label": "Telecom default"}),
    )
    .await;
    tag(&e, "industry/telecom").await;
    let (s, b) = sa(
        &e,
        "POST",
        "/api/layers",
        json!({
            "scope": "industry_dept",
            "industry": "telecom",
            "department": "support",
            "label": "Support",
            "areas": ["support-desk"]
        }),
    )
    .await;
    assert_eq!(s, StatusCode::CREATED, "create telecom support layer: {b}");
    add_row(
        &e,
        "industry_dept/telecom/support",
        "job_setting",
        "department_default",
        json!({"label": "Support default"}),
    )
    .await;
    tag(&e, "industry_dept/telecom/support").await;

    // Bind the tenant's generator use to the fake classifier provider.
    let im = person("u-im", &[]);
    let (s, b) = send(
        &e.app,
        req(
            "POST",
            "/api/providers",
            Some(im.as_str()),
            json!({
                "name": "Fake classifier",
                "kind": "openai",
                "base_url": base_url,
                "models": ["gpt-classify"],
                "secret": "sk-test"
            }),
        ),
    )
    .await;
    assert_eq!(s, StatusCode::CREATED, "create provider: {b}");
    let pid = b["id"].as_str().expect("provider id").to_string();
    let (s, b) = send(
        &e.app,
        req(
            "PUT",
            "/api/providers/uses/generator",
            Some(im.as_str()),
            json!({"provider_id": pid, "model": "gpt-classify"}),
        ),
    )
    .await;
    assert_eq!(s, StatusCode::OK, "bind generator use: {b}");

    let session = {
        let mut tx = begin_scoped(&e.state.db, tenant).await.unwrap();
        let s = store::insert_session(&mut tx, "u-admin", "s4 preferred", "create")
            .await
            .unwrap();
        tx.commit().await.unwrap();
        s
    };
    let t = tenant_ctx(tenant, "u-admin");
    let text = "We run a telecom support desk";

    // The admin accepted telecom/support: the proposal is telecom/support, not the first candidate.
    let picked: AuthoringProposal = draft_proposal(
        &e.state.db,
        &e.state,
        &t,
        &session,
        text,
        &[],
        Some(("telecom", "support")),
    )
    .await
    .expect("a proposal is drafted with the preferred candidate");
    assert_eq!(
        picked.payload["selection"]["industry"],
        json!("telecom"),
        "{}",
        picked.payload
    );
    assert_eq!(
        picked.payload["selection"]["departments"],
        json!(["industry_dept/telecom/support"]),
        "{}",
        picked.payload
    );
    let suggestions = picked.payload["suggestions"]
        .as_array()
        .expect("suggestions array");
    let industry_suggestion = suggestions
        .iter()
        .find(|s| s["field"] == json!("selection.industry"))
        .expect("selection.industry suggestion");
    assert_eq!(
        industry_suggestion["value"],
        json!("telecom"),
        "{industry_suggestion}"
    );
    let departments_suggestion = suggestions
        .iter()
        .find(|s| s["field"] == json!("selection.departments"))
        .expect("selection.departments suggestion");
    assert_eq!(
        departments_suggestion["value"],
        json!(["industry_dept/telecom/support"]),
        "{departments_suggestion}"
    );
    assert!(
        departments_suggestion["evidence"]
            .as_array()
            .unwrap()
            .iter()
            .any(|ev| ev["kind"] == json!("layer_key") && ev["quote"] == json!("base")),
        "the preferred candidate's classifier evidence is kept, proving the matching candidate \
         (not a synthetic pick) was chosen: {departments_suggestion}"
    );

    // With no preference the classifier's first candidate retail/customer_service is drafted.
    let defaulted: AuthoringProposal =
        draft_proposal(&e.state.db, &e.state, &t, &session, text, &[], None)
            .await
            .expect("a proposal is drafted without a preferred candidate");
    assert_eq!(
        defaulted.payload["selection"]["industry"],
        json!("retail"),
        "{}",
        defaulted.payload
    );
    assert_eq!(
        defaulted.payload["selection"]["departments"],
        json!([DEPARTMENT_LAYER]),
        "{}",
        defaulted.payload
    );
    assert_eq!(
        fake.bodies.lock().unwrap().len(),
        2,
        "one classifier call per drafted proposal"
    );
}

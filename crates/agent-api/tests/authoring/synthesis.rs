//! Slice S4 tests: ja-reuse.1, ja-write.1.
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
use axum::http::StatusCode;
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
    )
    .await
    .expect("a proposal is drafted");

    assert_eq!(proposal.kind, "create_job");
    assert_eq!(proposal.area, "jobs");
    assert_eq!(proposal.page, "J1");
    assert_eq!(proposal.state, "open");
    assert!(proposal.job_id.is_none(), "no job exists before accept");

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

    let accept_uri = format!("/api/authoring/proposals/{proposal_id}/accept");
    let (s, b) = send(&e.app, req("POST", &accept_uri, Some(&tok), json!({}))).await;
    assert_eq!(s, StatusCode::OK, "{b}");
    assert_eq!(b["proposal"]["id"], json!(proposal_id), "{b}");
    assert_eq!(b["proposal"]["state"], json!("accepted"), "{b}");
    assert_eq!(b["proposal"]["accepted_by"], json!("u-admin"), "{b}");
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
}

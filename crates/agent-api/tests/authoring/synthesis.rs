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
    AuthoringArtifact, AuthoringProposal, SOURCE_PLATFORM_DEFAULT, SOURCE_TENANT_EVIDENCE,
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

/// Scope the provider keyring (`p1`) and allow the loopback fake LLM as a private target of `tenant`.
fn configure_provider_env(
    vars: &mut std::collections::HashMap<String, String>,
    tenant: Uuid,
    port: u16,
) {
    let key = base64::engine::general_purpose::STANDARD.encode([5u8; 32]);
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
}

/// Bind the tenant's `generator` use to a new provider at `base_url`, acting as `sub`
/// (an integrations_manager).
async fn bind_generator_provider(e: &TestEnv, sub: &str, base_url: &str) -> Uuid {
    let tok = person(sub, &[]);
    let (s, b) = send(
        &e.app,
        req(
            "POST",
            "/api/providers",
            Some(&tok),
            json!({
                "name": format!("Fake {sub}"),
                "kind": "openai",
                "base_url": base_url,
                "models": ["gpt-test"],
                "secret": "sk-test",
            }),
        ),
    )
    .await;
    assert_eq!(s, StatusCode::CREATED, "create provider: {b}");
    let provider: Uuid = b["id"]
        .as_str()
        .expect("provider id")
        .parse()
        .expect("provider uuid");
    let (s, b) = send(
        &e.app,
        req(
            "PUT",
            "/api/providers/uses/generator",
            Some(&tok),
            json!({"provider_id": provider, "model": "gpt-test"}),
        ),
    )
    .await;
    assert_eq!(s, StatusCode::OK, "bind generator use: {b}");
    provider
}

/// One `knowledge_store` leaf of `tenant`; its id.
async fn insert_leaf(e: &TestEnv, tenant: Uuid, key: &str) -> Uuid {
    let id = Uuid::new_v4();
    sqlx::query(
        "INSERT INTO knowledge_store (tenant_id, id, key, label, parent_id, kind, region, updated_by) \
         VALUES ($1, $2, $3, $3, NULL, 'leaf', 'eu', 'test')",
    )
    .bind(tenant)
    .bind(id)
    .bind(key)
    .execute(&e.owner)
    .await
    .unwrap();
    id
}

/// One `authoring_session` row (owner pool); its id.
async fn insert_session_row(
    e: &TestEnv,
    tenant: Uuid,
    created_by: &str,
    scope: &str,
    leaf_store_id: Option<Uuid>,
) -> Uuid {
    let id = Uuid::new_v4();
    sqlx::query(
        "INSERT INTO authoring_session (tenant_id, id, created_by, title, scope, leaf_store_id) \
         VALUES ($1, $2, $3, 'test', $4, $5)",
    )
    .bind(tenant)
    .bind(id)
    .bind(created_by)
    .bind(scope)
    .bind(leaf_store_id)
    .execute(&e.owner)
    .await
    .unwrap();
    id
}

/// One `authoring_proposal` row (owner pool); its id.
#[allow(clippy::too_many_arguments)]
async fn insert_proposal_row(
    e: &TestEnv,
    tenant: Uuid,
    session: Uuid,
    job_id: Option<Uuid>,
    kind: &str,
    area: &str,
    page: &str,
    target_kind: &str,
    payload: &Value,
) -> Uuid {
    sqlx::query_scalar(
        "INSERT INTO authoring_proposal \
            (tenant_id, session_id, job_id, kind, area, page, target_kind, payload) \
         VALUES ($1, $2, $3, $4, $5, $6, $7, $8) RETURNING id",
    )
    .bind(tenant)
    .bind(session)
    .bind(job_id)
    .bind(kind)
    .bind(area)
    .bind(page)
    .bind(target_kind)
    .bind(payload)
    .fetch_one(&e.owner)
    .await
    .unwrap()
}

async fn accept(e: &TestEnv, proposal: Uuid, token: &str) -> (StatusCode, Value) {
    send(
        &e.app,
        req(
            "POST",
            &format!("/api/authoring/proposals/{proposal}/accept"),
            Some(token),
            json!({}),
        ),
    )
    .await
}

/// Add one `stage_knowledge_kind` row on the department layer, bump the department tag and the job layer tag
/// so the newest template pins it, then create a contract job on that newest template.
async fn job_on_newest_template_with_kind(
    e: &TestEnv,
    tenant: Uuid,
    kind_key: &str,
    fields: Value,
    bump_key: &str,
) -> design_contract::ContractJob {
    add_row(
        e,
        DEPARTMENT_LAYER,
        "stage_knowledge_kind",
        kind_key,
        fields,
    )
    .await;
    tag(e, DEPARTMENT_LAYER).await;
    add_row(
        e,
        common::platform::JOB_LAYER,
        "job_setting",
        bump_key,
        json!({"label": "Bump"}),
    )
    .await;
    tag(e, common::platform::JOB_LAYER).await;
    let template = design_contract::latest_template(e).await;
    design_contract::new_job_for_on(e, tenant, template).await
}

/// Clear the job's knowledge-kind binding so the kind is unbound (a template-sourced pack pin or the
/// fixture store a contract job bound).
async fn clear_kind_binding(e: &TestEnv, job_id: Uuid, stage: &str, kind: &str) {
    sqlx::query(
        "UPDATE job_knowledge_kind SET store_path = NULL, packs = '{}' \
          WHERE job_id = $1 AND stage = $2 AND kind = $3",
    )
    .bind(job_id)
    .bind(stage)
    .bind(kind)
    .execute(&e.owner)
    .await
    .unwrap();
}

/// A minimal valid chat-completions answer for the journey accept tests (the run start never calls the
/// model; the provider only needs to resolve and netguard-check).
async fn journey_completions() -> Json<Value> {
    Json(json!({
        "choices": [{
            "message": {"role": "assistant", "content": "{}"},
            "finish_reason": "stop"
        }],
        "usage": {"prompt_tokens": 1, "completion_tokens": 1},
    }))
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
    let proposals = draft_proposal(
        &e.state.db,
        &e.state,
        &t,
        &session,
        "We run a retail customer service desk",
        &[],
        None,
        None,
    )
    .await
    .expect("a proposal is drafted");
    assert_eq!(
        proposals.len(),
        1,
        "create scope drafts one create_job proposal"
    );
    let proposal: AuthoringProposal = proposals.into_iter().next().unwrap();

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
    let knowledge_proposal: Uuid = sqlx::query_scalar(
        "INSERT INTO authoring_proposal \
            (tenant_id, session_id, job_id, kind, area, page, target_kind, payload) \
         VALUES ($1, $2, $3, 'knowledge_kind', 'knowledge', 'J10', 'support|policy.returns', $4) \
         RETURNING id",
    )
    .bind(f.tenant)
    .bind(session_id)
    .bind(f.job.job_id)
    .bind(json!({"stage": "support", "kind": "policy.returns"}))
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

    // a job_designer holds an accepting role but not the selection's owning role: the refusal names release_manager
    let (s, b) = send(&e.app, req("POST", &sel_uri, Some(&designer), json!({}))).await;
    assert_eq!(s, StatusCode::FORBIDDEN, "{b}");
    assert_eq!(b["error"]["code"], json!("forbidden"), "{b}");
    assert_eq!(b["error"]["missing_role"], json!("release_manager"), "{b}");

    // a release_manager holds an accepting role but not the knowledge proposal's owning role: the refusal names
    // job_designer
    let know_uri = format!("/api/authoring/proposals/{knowledge_proposal}/accept");
    let (s, b) = send(&e.app, req("POST", &know_uri, Some(&release), json!({}))).await;
    assert_eq!(s, StatusCode::FORBIDDEN, "{b}");
    assert_eq!(b["error"]["code"], json!("forbidden"), "{b}");
    assert_eq!(b["error"]["missing_role"], json!("job_designer"), "{b}");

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

    // The admin accepted telecom/support: the proposal is telecom/support, not the first candidate, and
    // the classifier is not called at all for a valid admin pick.
    let picked_vec = draft_proposal(
        &e.state.db,
        &e.state,
        &t,
        &session,
        text,
        &[],
        Some(("telecom", "support")),
        None,
    )
    .await
    .expect("a proposal is drafted with the preferred candidate");
    assert_eq!(picked_vec.len(), 1, "one create_job proposal");
    let picked: AuthoringProposal = picked_vec.into_iter().next().unwrap();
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
            .any(|ev| ev["kind"] == json!("layer_key")
                && ev["quote"] == json!("industry_dept/telecom/support")),
        "the admin pick's layer key evidence: {departments_suggestion}"
    );
    assert!(
        departments_suggestion["evidence"]
            .as_array()
            .unwrap()
            .iter()
            .any(|ev| ev["kind"] == json!("request")
                && ev["quote"] == json!("admin picked industry=telecom department=support")),
        "the admin pick's request evidence: {departments_suggestion}"
    );
    assert!(
        !departments_suggestion["evidence"]
            .as_array()
            .unwrap()
            .iter()
            .any(|ev| ev["quote"] == json!("base")),
        "an admin pick carries admin-pick evidence, not classifier evidence: {departments_suggestion}"
    );

    // With no preference the classifier's first candidate retail/customer_service is drafted.
    let defaulted_vec = draft_proposal(&e.state.db, &e.state, &t, &session, text, &[], None, None)
        .await
        .expect("a proposal is drafted without a preferred candidate");
    assert_eq!(defaulted_vec.len(), 1, "one create_job proposal");
    let defaulted: AuthoringProposal = defaulted_vec.into_iter().next().unwrap();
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
        1,
        "one classifier call total: the preferred pick short-circuits the classifier"
    );
}

/// Deterministic axis suggestions from the published profile: the offering's `retail_ecommerce` profile
/// is tagged in `base` with `order_type = [discrete]`; a seeded `axis_rule` that fires on that condition
/// appears as evidence on the `axis.order_type` suggestion.
#[tokio::test]
async fn ja_reuse_1_axis_suggestion_carries_fired_rule() {
    let e = common::env().await;

    sqlx::query(
        "INSERT INTO axis (key, label, description, cardinality, object, milestone) \
         VALUES ('order_type', 'Order type', '', 'one', 'Order', 'M1') ON CONFLICT (key) DO NOTHING",
    )
    .execute(&e.owner)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO axis_value (axis, key, label, added_by) \
         VALUES ('order_type', 'discrete', 'Discrete', 'test') ON CONFLICT (axis, key) DO NOTHING",
    )
    .execute(&e.owner)
    .await
    .unwrap();
    let (s, b) = sa(
        &e,
        "POST",
        "/api/axis-rules",
        json!({
            "key": "s4_fires",
            "priority": 10,
            "condition": {"eq": ["order_type", "discrete"]},
            "adds": {"key": "MeterPoint", "label": "Meter point"}
        }),
    )
    .await;
    assert_eq!(s, StatusCode::CREATED, "create axis rule: {b}");

    let tenant = Uuid::new_v4();
    insert_tenant(&e.owner, tenant, &format!("S4 axis {tenant}")).await;
    sqlx::query(
        "UPDATE tenants SET industry = $2, departments = $3, region = NULL, languages = $4 WHERE id = $1",
    )
    .bind(tenant)
    .bind("retail")
    .bind(vec![DEPARTMENT_LAYER.to_string()])
    .bind(vec!["en".to_string()])
    .execute(&e.owner)
    .await
    .unwrap();
    let session = {
        let mut tx = begin_scoped(&e.state.db, tenant).await.unwrap();
        let s = store::insert_session(&mut tx, "u-admin", "s4 axis", "create")
            .await
            .unwrap();
        tx.commit().await.unwrap();
        s
    };
    let t = tenant_ctx(tenant, "u-admin");
    let proposals = draft_proposal(
        &e.state.db,
        &e.state,
        &t,
        &session,
        "We run a retail customer service desk",
        &[],
        None,
        None,
    )
    .await
    .expect("a proposal is drafted");
    assert_eq!(proposals.len(), 1, "one create_job proposal");
    let suggestions = proposals[0].payload["suggestions"]
        .as_array()
        .expect("suggestions array");
    let axis = suggestions
        .iter()
        .find(|s| s["field"] == json!("axis.order_type"))
        .unwrap_or_else(|| panic!("no axis.order_type suggestion: {suggestions:?}"));
    assert_eq!(axis["value"], json!(["discrete"]), "{axis}");
    assert_eq!(axis["source"], json!(SOURCE_PLATFORM_DEFAULT), "{axis}");
    let evidence = axis["evidence"].as_array().expect("evidence array");
    assert!(
        evidence
            .iter()
            .any(|ev| ev["kind"] == json!("profile") && ev["quote"] == json!("retail_ecommerce")),
        "profile key evidence: {axis}"
    );
    assert!(
        evidence.iter().any(|ev| ev["kind"] == json!("axis_rule")
            && ev["quote"] == json!("s4_fires (profile/s4_fires): order_type = discrete")),
        "the fired rule's evidence: {axis}"
    );
}

/// D111 region sub-layers: a stage_knowledge_kind row on the department's region sub-layer folds into
/// the department's knowledge seeds when the selection names that region.
#[tokio::test]
async fn ja_reuse_1_region_sublayer_knowledge_kind_folded() {
    let e = common::env().await;

    let (s, b) = sa(
        &e,
        "POST",
        "/api/layers",
        json!({
            "scope": "industry_dept",
            "industry": "retail",
            "department": "customer_service",
            "region": "nl",
            "label": "Customer service NL"
        }),
    )
    .await;
    assert_eq!(s, StatusCode::CREATED, "create region sub-layer: {b}");
    assert_eq!(
        b["key"],
        json!(format!("{DEPARTMENT_LAYER}/region/nl")),
        "{b}"
    );
    let region_layer_id = b["id"].as_str().expect("region layer id").to_string();
    let (s, b) = sa(
        &e,
        "POST",
        &format!("/api/layers/{region_layer_id}/rows"),
        json!({
            "kind": "stage_knowledge_kind",
            "key": "support|regional_policy",
            "op": "add",
            "fields": {"label": "Regional policy", "required": true}
        }),
    )
    .await;
    assert_eq!(s, StatusCode::CREATED, "add region knowledge kind: {b}");
    tag(&e, DEPARTMENT_LAYER).await;

    let tenant = Uuid::new_v4();
    insert_tenant(&e.owner, tenant, &format!("S4 region {tenant}")).await;
    sqlx::query(
        "UPDATE tenants SET industry = $2, departments = $3, region = $4, languages = $5 WHERE id = $1",
    )
    .bind(tenant)
    .bind("retail")
    .bind(vec![DEPARTMENT_LAYER.to_string()])
    .bind("nl")
    .bind(vec!["en".to_string()])
    .execute(&e.owner)
    .await
    .unwrap();
    let session = {
        let mut tx = begin_scoped(&e.state.db, tenant).await.unwrap();
        let s = store::insert_session(&mut tx, "u-admin", "s4 region", "create")
            .await
            .unwrap();
        tx.commit().await.unwrap();
        s
    };
    let t = tenant_ctx(tenant, "u-admin");
    let proposals = draft_proposal(
        &e.state.db,
        &e.state,
        &t,
        &session,
        "",
        &[],
        Some(("retail", "customer_service")),
        None,
    )
    .await
    .expect("a proposal is drafted");
    assert_eq!(proposals.len(), 1, "one create_job proposal");
    let selection = &proposals[0].payload["selection"];
    assert_eq!(selection["region"], json!("nl"), "{selection}");
    let suggestions = proposals[0].payload["suggestions"]
        .as_array()
        .expect("suggestions array");
    let seed = suggestions
        .iter()
        .find(|s| s["field"] == json!("knowledge_kind.support.regional_policy"))
        .unwrap_or_else(|| panic!("region sub-layer kind is folded: {suggestions:?}"));
    assert_eq!(seed["value"]["required"], json!(true), "{seed}");
    assert!(
        seed["evidence"]
            .as_array()
            .unwrap()
            .iter()
            .any(|ev| ev["kind"] == json!("knowledge_kind")
                && ev["quote"] == json!("support|regional_policy")),
        "{seed}"
    );
}

/// Existing-job proposals: a `selection` proposal for the named job carries the proposed selection and
/// the current `job_target` selection, differs from it (the tenant region fills the absent region), and is
/// acceptable through the ordinary D54 accept route; an unknown job key is refused 422 `unknown_job`.
#[tokio::test]
async fn ja_write_existing_job_selection_proposal_and_accept() {
    let e = common::env().await;
    let f = design_contract::new_job(&e).await;
    // the job_target fixture row starts with a NULL timestamp; give it a real baseline
    sqlx::query(
        "UPDATE job_target SET updated_at = now(), updated_by = 'fixture' WHERE job_id = $1",
    )
    .bind(f.job.job_id)
    .execute(&e.owner)
    .await
    .unwrap();
    insert_user(&e.owner, "u-admin", f.tenant, "tenant_admin").await;
    sqlx::query(
        "UPDATE tenants SET industry = 'retail', departments = $2, region = 'eu', languages = $3 WHERE id = $1",
    )
    .bind(f.tenant)
    .bind(vec![DEPARTMENT_LAYER.to_string()])
    .bind(vec!["en".to_string()])
    .execute(&e.owner)
    .await
    .unwrap();

    let session = {
        let mut tx = begin_scoped(&e.state.db, f.tenant).await.unwrap();
        let s = store::insert_session(&mut tx, "u-admin", "s4 existing", "review")
            .await
            .unwrap();
        tx.commit().await.unwrap();
        s
    };
    let t = tenant_ctx(f.tenant, "u-admin");

    let err = draft_proposal(
        &e.state.db,
        &e.state,
        &t,
        &session,
        "",
        &[],
        Some(("retail", "customer_service")),
        Some("no_such_job"),
    )
    .await
    .expect_err("an unknown job key is refused");
    assert_eq!(err.code(), "unknown_job");

    let proposals = draft_proposal(
        &e.state.db,
        &e.state,
        &t,
        &session,
        "",
        &[],
        Some(("retail", "customer_service")),
        Some(f.job.job_key.as_str()),
    )
    .await
    .expect("existing-job proposals are drafted");
    assert_eq!(
        proposals
            .iter()
            .map(|p| p.kind.as_str())
            .collect::<Vec<_>>(),
        vec!["selection", "journey_draft"],
        "the offering has no knowledge kinds to bind; journey_draft is appended after selection"
    );
    let sp = &proposals[0];
    assert_eq!(sp.kind, "selection");
    assert_eq!(sp.area, "release");
    assert_eq!(sp.page, "J14");
    assert_eq!(sp.target_kind, "selection");
    assert_eq!(sp.job_id, Some(f.job.job_id));
    assert_eq!(sp.state, "open");
    assert_eq!(sp.result, json!({}), "result is empty until accepted");

    let job_label: String = sqlx::query_scalar("SELECT label FROM jobs WHERE id = $1")
        .bind(f.job.job_id)
        .fetch_one(&e.owner)
        .await
        .unwrap();
    let payload = &sp.payload;
    assert_eq!(payload["job_key"], json!(f.job.job_key), "{payload}");
    assert_eq!(payload["job_label"], json!(job_label), "{payload}");
    assert!(payload["current_selection"].is_object(), "{payload}");
    assert!(payload["waived_question_ids"].is_array(), "{payload}");
    let proposed = &payload["selection"];
    let current = &payload["current_selection"];
    assert_ne!(
        proposed, current,
        "the proposed selection differs from job_target"
    );
    assert_eq!(proposed["region"], json!("eu"), "{proposed}");
    assert_eq!(proposed["industry"], json!("retail"), "{proposed}");
    assert_eq!(
        proposed["departments"],
        json!([DEPARTMENT_LAYER]),
        "{proposed}"
    );
    assert_eq!(current["region"], Value::Null, "{current}");
    // RM1: the draft-time baseline is the stored job_target.updated_at as an RFC3339 instant
    let stored_updated_at: chrono::DateTime<chrono::Utc> =
        sqlx::query_scalar("SELECT updated_at FROM job_target WHERE job_id = $1")
            .bind(f.job.job_id)
            .fetch_one(&e.owner)
            .await
            .unwrap();
    let baseline = payload["expected_updated_at"]
        .as_str()
        .expect("selection payload carries the draft-time baseline");
    let parsed = chrono::DateTime::parse_from_rfc3339(baseline)
        .expect("RFC3339 baseline")
        .with_timezone(&chrono::Utc);
    assert_eq!(parsed, stored_updated_at, "{baseline}");
    let suggestions = payload["suggestions"]
        .as_array()
        .expect("suggestions array");
    assert!(
        suggestions
            .iter()
            .any(|s| s["field"] == json!("selection.languages")),
        "{suggestions:?}"
    );

    // E2: the journey_draft proposal names the job, its current department leaf and a bounded description
    let jp = &proposals[1];
    assert_eq!(jp.kind, "journey_draft");
    assert_eq!(jp.area, "journey");
    assert_eq!(jp.page, "J4");
    assert_eq!(jp.target_kind, "activity");
    assert_eq!(jp.job_id, Some(f.job.job_id));
    assert_eq!(jp.state, "open");
    assert_eq!(
        jp.payload["job_key"],
        json!(f.job.job_key),
        "{}",
        jp.payload
    );
    assert_eq!(jp.payload["job_label"], json!(job_label), "{}", jp.payload);
    assert_eq!(
        jp.payload["department"],
        json!("customer_service"),
        "the chosen department is already in the job's selection: {}",
        jp.payload
    );
    let desc = jp.payload["description"]
        .as_str()
        .expect("journey description");
    assert!(!desc.is_empty(), "{}", jp.payload);
    assert!(desc.chars().count() <= 4000, "{desc}");
    assert!(
        desc.contains("admin picked industry=retail department=customer_service"),
        "the request/evidence summary is included: {desc}"
    );
    assert!(jp.payload["evidence"].is_array(), "{}", jp.payload);

    // The proposed selection is acceptable through the ordinary D54 accept route.
    let tok = person("u-admin", &[]);
    let accept_uri = format!("/api/authoring/proposals/{}/accept", sp.id);
    let (s, b) = send(&e.app, req("POST", &accept_uri, Some(&tok), json!({}))).await;
    assert_eq!(s, StatusCode::OK, "{b}");
    assert_eq!(b["proposal"]["state"], json!("accepted"), "{b}");
    assert_eq!(b["proposal"]["result"], json!({}), "{b}");
    let stored: Value = sqlx::query_scalar("SELECT selection FROM job_target WHERE job_id = $1")
        .bind(f.job.job_id)
        .fetch_one(&e.owner)
        .await
        .unwrap();
    assert_eq!(
        &stored, proposed,
        "the accepted selection is the job_target"
    );
}

/// RM8: a required seed with no packs and not `tenant_data` has no actionable binding, so no
/// `knowledge_kind` proposal is drafted for it (the draft still carries selection + journey_draft).
#[tokio::test]
async fn ja_write_existing_job_unactionable_knowledge_seed_is_not_proposed() {
    let e = common::env().await;
    add_row(
        &e,
        DEPARTMENT_LAYER,
        "stage_knowledge_kind",
        "support|policy.returns",
        json!({"label": "Returns policy", "required": true}),
    )
    .await;
    tag(&e, DEPARTMENT_LAYER).await;
    add_row(
        &e,
        common::platform::JOB_LAYER,
        "job_setting",
        "s4_template_bump",
        json!({"label": "Template bump"}),
    )
    .await;
    tag(&e, common::platform::JOB_LAYER).await;

    let tenant = Uuid::now_v7();
    let template = design_contract::latest_template(&e).await;
    let f = design_contract::new_job_for_on(&e, tenant, template).await;
    // the contract job bound its required kinds (fixture store); clear the binding so it is unbound
    clear_kind_binding(&e, f.job.job_id, "support", "policy.returns").await;

    let session = insert_session_row(&e, tenant, "u-admin", "review", None).await;
    let session_model = {
        let mut tx = begin_scoped(&e.state.db, tenant).await.unwrap();
        let s = store::get_session(&mut tx, session).await.unwrap();
        tx.commit().await.unwrap();
        s
    };
    let t = tenant_ctx(tenant, "u-admin");
    let proposals = draft_proposal(
        &e.state.db,
        &e.state,
        &t,
        &session_model,
        "update returns policy",
        &[],
        Some(("retail", "customer_service")),
        Some(f.job.job_key.as_str()),
    )
    .await
    .expect("existing-job proposals are drafted");
    assert_eq!(proposals[0].kind, "selection");
    assert_eq!(proposals.last().unwrap().kind, "journey_draft");
    assert!(
        proposals.iter().all(|p| p.kind != "knowledge_kind"),
        "a seed with no packs and not tenant_data is not actionable: {:?}",
        proposals
            .iter()
            .map(|p| (&p.kind, &p.target_kind))
            .collect::<Vec<_>>()
    );
}

/// RM8 tenant_data rules: a tenant_data seed is drafted (with `store`) only when the session has a
/// bindable leaf store; accepting that proposal binds the kind (store_path + draft_ledger row + accepted
/// result `{}`).
#[tokio::test]
async fn knowledge_kind_tenant_data_proposal_needs_leaf_store_and_accept_binds_kind() {
    let e = common::env().await;
    let tenant = Uuid::now_v7();
    let f = job_on_newest_template_with_kind(
        &e,
        tenant,
        "support|policy.returns",
        json!({"label": "Returns policy", "required": true, "tenant_data": true}),
        "s4_tenant_data_bump",
    )
    .await;
    insert_user(&e.owner, "u-jd", tenant, "job_designer").await;
    clear_kind_binding(&e, f.job.job_id, "support", "policy.returns").await;
    let t = tenant_ctx(tenant, "u-jd");

    // without a session leaf store: not drafted
    let no_leaf_session = insert_session_row(&e, tenant, "u-jd", "review", None).await;
    let no_leaf_model = {
        let mut tx = begin_scoped(&e.state.db, tenant).await.unwrap();
        let s = store::get_session(&mut tx, no_leaf_session).await.unwrap();
        tx.commit().await.unwrap();
        s
    };
    let empty = draft_proposal(
        &e.state.db,
        &e.state,
        &t,
        &no_leaf_model,
        "",
        &[],
        Some(("retail", "customer_service")),
        Some(f.job.job_key.as_str()),
    )
    .await
    .expect("proposals are drafted");
    assert!(
        empty.iter().all(|p| p.kind != "knowledge_kind"),
        "no leaf store: tenant_data has no actionable store: {:?}",
        empty
            .iter()
            .map(|p| (&p.kind, &p.target_kind))
            .collect::<Vec<_>>()
    );

    // with a leaf store: drafted with store = leaf path
    let leaf = insert_leaf(&e, tenant, "support").await;
    let session = insert_session_row(&e, tenant, "u-jd", "review", Some(leaf)).await;
    let session_model = {
        let mut tx = begin_scoped(&e.state.db, tenant).await.unwrap();
        let s = store::get_session(&mut tx, session).await.unwrap();
        tx.commit().await.unwrap();
        s
    };
    let proposals = draft_proposal(
        &e.state.db,
        &e.state,
        &t,
        &session_model,
        "",
        &[],
        Some(("retail", "customer_service")),
        Some(f.job.job_key.as_str()),
    )
    .await
    .expect("proposals are drafted");
    assert_eq!(proposals[0].kind, "selection");
    let kp = proposals
        .iter()
        .find(|p| p.kind == "knowledge_kind" && p.target_kind == "support|policy.returns")
        .unwrap_or_else(|| {
            panic!(
                "no knowledge_kind proposal: {:?}",
                proposals
                    .iter()
                    .map(|p| (&p.kind, &p.target_kind))
                    .collect::<Vec<_>>()
            )
        });
    assert_eq!(kp.job_id, Some(f.job.job_id));
    assert_eq!(kp.area, "knowledge");
    assert_eq!(kp.page, "J10");
    assert_eq!(kp.payload["stage"], json!("support"), "{}", kp.payload);
    assert_eq!(
        kp.payload["kind"],
        json!("policy.returns"),
        "{}",
        kp.payload
    );
    assert_eq!(kp.payload["store"], json!("support"), "{}", kp.payload);
    assert!(
        kp.payload.get("packs").is_none(),
        "no template packs to pin: {}",
        kp.payload
    );
    assert_eq!(
        kp.payload["job_key"],
        json!(f.job.job_key),
        "{}",
        kp.payload
    );
    assert_eq!(
        kp.payload["waived_question_ids"],
        json!([]),
        "{}",
        kp.payload
    );
    let suggestions = kp.payload["suggestions"]
        .as_array()
        .expect("kind suggestions");
    assert_eq!(suggestions.len(), 1, "{suggestions:?}");
    assert_eq!(
        suggestions[0]["field"],
        json!("knowledge_kind.support.policy.returns")
    );
    assert_eq!(suggestions[0]["value"]["required"], json!(true));

    // accept binds the kind
    let ledger_before: i64 =
        sqlx::query_scalar("SELECT count(*) FROM draft_ledger WHERE job_id = $1")
            .bind(f.job.job_id)
            .fetch_one(&e.owner)
            .await
            .unwrap();
    let jd = person("u-jd", &[]);
    let (s, b) = accept(&e, kp.id, &jd).await;
    assert_eq!(s, StatusCode::OK, "{b}");
    assert_eq!(b["proposal"]["state"], json!("accepted"), "{b}");
    assert_eq!(b["proposal"]["accepted_by"], json!("u-jd"), "{b}");
    assert_eq!(b["proposal"]["result"], json!({}), "{b}");
    let ledger_id = b["draft_ledger_id"].as_i64().expect("draft_ledger_id");
    assert_eq!(b["proposal"]["ledger_id"], json!(ledger_id), "{b}");
    let stored: Option<String> = sqlx::query_scalar(
        "SELECT store_path FROM job_knowledge_kind \
          WHERE job_id = $1 AND stage = 'support' AND kind = 'policy.returns'",
    )
    .bind(f.job.job_id)
    .fetch_one(&e.owner)
    .await
    .unwrap();
    assert_eq!(
        stored.as_deref(),
        Some("support"),
        "the accepted proposal bound the kind"
    );
    let ledger_after: i64 =
        sqlx::query_scalar("SELECT count(*) FROM draft_ledger WHERE job_id = $1")
            .bind(f.job.job_id)
            .fetch_one(&e.owner)
            .await
            .unwrap();
    assert_eq!(ledger_after, ledger_before + 1, "one design ledger row");
    let (l_kind, l_area, l_page): (String, String, String) =
        sqlx::query_as("SELECT kind, area, page FROM draft_ledger WHERE id = $1")
            .bind(ledger_id)
            .fetch_one(&e.owner)
            .await
            .unwrap();
    assert_eq!(
        (l_kind.as_str(), l_area.as_str(), l_page.as_str()),
        ("knowledge", "knowledge", "J10")
    );
    // double accept refused
    let (s, b) = accept(&e, kp.id, &jd).await;
    assert_eq!(s, StatusCode::CONFLICT, "{b}");
    assert_eq!(b["error"]["code"], json!("proposal_not_open"), "{b}");
}

/// RM8: a `tenant_data` kind needs the session's leaf store even when the department pins a
/// platform pack: with a pinnable pack and no leaf it is not drafted; with a leaf it is drafted
/// with the pack pin and the leaf store path.
#[tokio::test]
async fn knowledge_kind_tenant_data_with_pinnable_pack_still_requires_session_leaf() {
    let e = common::env().await;
    let tenant = Uuid::now_v7();
    // Mirror job_on_newest_template_with_kind, with the pack row between the kind row and the
    // layer tag (a knowledge_pack may only name a kind the layer already declares).
    add_row(
        &e,
        DEPARTMENT_LAYER,
        "stage_knowledge_kind",
        "support|policy.tenant_pack_rule",
        json!({"label": "Returns policy", "required": true, "tenant_data": true}),
    )
    .await;
    add_row(
        &e,
        DEPARTMENT_LAYER,
        "knowledge_pack",
        "support|policy.tenant_pack_rule|care_pack",
        json!({"version": 1}),
    )
    .await;
    tag(&e, DEPARTMENT_LAYER).await;
    add_row(
        &e,
        common::platform::JOB_LAYER,
        "job_setting",
        "s4_tenant_data_pack_bump",
        json!({"label": "Bump"}),
    )
    .await;
    tag(&e, common::platform::JOB_LAYER).await;
    let template = design_contract::latest_template(&e).await;
    let f = design_contract::new_job_for_on(&e, tenant, template).await;
    insert_user(&e.owner, "u-jd", tenant, "job_designer").await;
    clear_kind_binding(&e, f.job.job_id, "support", "policy.tenant_pack_rule").await;
    let t = tenant_ctx(tenant, "u-jd");

    // with a pinnable pack but no session leaf: not drafted
    let no_leaf_session = insert_session_row(&e, tenant, "u-jd", "review", None).await;
    let no_leaf_model = session_model(&e, tenant, no_leaf_session).await;
    let empty = draft_proposal(
        &e.state.db,
        &e.state,
        &t,
        &no_leaf_model,
        "",
        &[],
        Some(("retail", "customer_service")),
        Some(f.job.job_key.as_str()),
    )
    .await
    .expect("proposals are drafted");
    assert!(
        empty.iter().all(|p| p.kind != "knowledge_kind"),
        "no leaf store: a tenant_data kind with a pack is not actionable: {:?}",
        empty
            .iter()
            .map(|p| (&p.kind, &p.target_kind))
            .collect::<Vec<_>>()
    );

    // with a session leaf store: drafted with the pack pins and the leaf store path
    let leaf = insert_leaf(&e, tenant, "support").await;
    let session = insert_session_row(&e, tenant, "u-jd", "review", Some(leaf)).await;
    let model = session_model(&e, tenant, session).await;
    let proposals = draft_proposal(
        &e.state.db,
        &e.state,
        &t,
        &model,
        "",
        &[],
        Some(("retail", "customer_service")),
        Some(f.job.job_key.as_str()),
    )
    .await
    .expect("proposals are drafted");
    let kp = proposals
        .iter()
        .find(|p| p.kind == "knowledge_kind" && p.target_kind == "support|policy.tenant_pack_rule")
        .unwrap_or_else(|| {
            panic!(
                "no knowledge_kind proposal: {:?}",
                proposals
                    .iter()
                    .map(|p| (&p.kind, &p.target_kind))
                    .collect::<Vec<_>>()
            )
        });
    assert_eq!(kp.payload["store"], json!("support"), "{}", kp.payload);
    assert_eq!(
        kp.payload["packs"],
        json!(["care_pack@1"]),
        "{}",
        kp.payload
    );
}

/// M9: at most three knowledge_kind proposals are drafted per job, in (stage, kind) order, each
/// carrying its template pack pins.
#[tokio::test]
async fn knowledge_kind_proposals_are_capped_at_three() {
    let e = common::env().await;
    let tenant = Uuid::now_v7();
    for kind in ["a", "b", "c", "d", "e"] {
        let key = format!("support|policy.{kind}");
        add_row(
            &e,
            DEPARTMENT_LAYER,
            "stage_knowledge_kind",
            &key,
            json!({"label": format!("Policy {kind}"), "required": true}),
        )
        .await;
        add_row(
            &e,
            DEPARTMENT_LAYER,
            "knowledge_pack",
            &format!("{key}|care_pack"),
            json!({"version": 1}),
        )
        .await;
    }
    tag(&e, DEPARTMENT_LAYER).await;
    add_row(
        &e,
        common::platform::JOB_LAYER,
        "job_setting",
        "s4_kind_cap_bump",
        json!({"label": "Bump"}),
    )
    .await;
    tag(&e, common::platform::JOB_LAYER).await;
    let template = design_contract::latest_template(&e).await;
    let f = design_contract::new_job_for_on(&e, tenant, template).await;
    sqlx::query("UPDATE job_knowledge_kind SET store_path = NULL, packs = '{}' WHERE job_id = $1")
        .bind(f.job.job_id)
        .execute(&e.owner)
        .await
        .unwrap();
    let session = insert_session_row(&e, tenant, "u-admin", "review", None).await;
    let session_model = {
        let mut tx = begin_scoped(&e.state.db, tenant).await.unwrap();
        let s = store::get_session(&mut tx, session).await.unwrap();
        tx.commit().await.unwrap();
        s
    };
    let t = tenant_ctx(tenant, "u-admin");
    let proposals = draft_proposal(
        &e.state.db,
        &e.state,
        &t,
        &session_model,
        "",
        &[],
        Some(("retail", "customer_service")),
        Some(f.job.job_key.as_str()),
    )
    .await
    .expect("proposals are drafted");
    let kinds: Vec<&str> = proposals
        .iter()
        .filter(|p| p.kind == "knowledge_kind")
        .map(|p| p.target_kind.as_str())
        .collect();
    assert_eq!(
        kinds,
        vec!["support|policy.a", "support|policy.b", "support|policy.c"],
        "capped at three in (stage, kind) order"
    );
    let kp = proposals
        .iter()
        .find(|p| p.kind == "knowledge_kind")
        .expect("a knowledge_kind proposal");
    assert_eq!(kp.payload["packs"], json!(["care_pack@1"]));
}

/// Journey accept test fixture.
struct JourneyFixture {
    e: TestEnv,
    tenant: Uuid,
    job_id: Uuid,
    job_key: String,
    job_label: String,
    jd: String,
    release: String,
    observer: String,
    provider: Option<Uuid>,
}

/// A tenant with a contract job and the accept-role members; when `with_provider` a fake loopback
/// generator provider is bound to the tenant's `generator` use.
async fn journey_fixture(with_provider: bool) -> JourneyFixture {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let app = Router::new().route("/v1/chat/completions", post(journey_completions));
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let tenant = Uuid::now_v7();
    let e = common::env_with(|vars| configure_provider_env(vars, tenant, addr.port())).await;
    let job = design_contract::new_job_for_on(
        &e,
        tenant,
        (
            common::platform::JOB_LAYER.to_owned(),
            common::platform::VERSION,
        ),
    )
    .await;
    insert_user(&e.owner, "u-admin", tenant, "tenant_admin").await;
    insert_user(&e.owner, "u-jd", tenant, "job_designer").await;
    insert_user(&e.owner, "u-release", tenant, "release_manager").await;
    insert_user(&e.owner, "u-plain", tenant, "tenant_user").await;
    insert_user(&e.owner, "u-im", tenant, "integrations_manager").await;
    let provider = if with_provider {
        Some(bind_generator_provider(&e, "u-im", &format!("http://{addr}/v1")).await)
    } else {
        None
    };
    let job_label: String = sqlx::query_scalar("SELECT label FROM jobs WHERE id = $1")
        .bind(job.job.job_id)
        .fetch_one(&e.owner)
        .await
        .unwrap();
    JourneyFixture {
        e,
        tenant,
        job_id: job.job.job_id,
        job_key: job.job.job_key,
        job_label,
        jd: person("u-jd", &[]),
        release: person("u-release", &[]),
        observer: person("u-plain", &[]),
        provider,
    }
}

/// E2: accepting a journey_draft proposal starts a tenant generator run (scope tenant, tenant_byo,
/// provider snapshot, steps/stages, audit generator.start) and no design draft_ledger write; the
/// proposal records the run id in result. Role gates: release_manager lacks job_designer, an observer
/// is refused before the read; a second accept is refused proposal_not_open with one run.
#[tokio::test]
async fn journey_draft_accept_starts_tenant_generator_run() {
    let fx = journey_fixture(true).await;
    assert!(fx.provider.is_some());
    let session = insert_session_row(&fx.e, fx.tenant, "u-admin", "review", None).await;
    let payload = json!({
        "job_key": fx.job_key,
        "job_label": fx.job_label,
        "department": "customer_service",
        "description": "Refine the customer service journey",
    });
    let proposal = insert_proposal_row(
        &fx.e,
        fx.tenant,
        session,
        Some(fx.job_id),
        "journey_draft",
        "journey",
        "J4",
        "activity",
        &payload,
    )
    .await;

    // role gates
    let (s, b) = accept(&fx.e, proposal, &fx.release).await;
    assert_eq!(s, StatusCode::FORBIDDEN, "{b}");
    assert_eq!(b["error"]["code"], json!("forbidden"), "{b}");
    assert_eq!(b["error"]["missing_role"], json!("job_designer"), "{b}");
    let (s, b) = accept(&fx.e, proposal, &fx.observer).await;
    assert_eq!(s, StatusCode::FORBIDDEN, "{b}");
    assert_eq!(b["error"]["code"], json!("forbidden"), "{b}");
    assert_eq!(b["error"]["missing_role"], json!("tenant_admin"), "{b}");
    let still_open: String =
        sqlx::query_scalar("SELECT state FROM authoring_proposal WHERE id = $1")
            .bind(proposal)
            .fetch_one(&fx.e.owner)
            .await
            .unwrap();
    assert_eq!(still_open, "open");

    let ledger_before: i64 =
        sqlx::query_scalar("SELECT count(*) FROM draft_ledger WHERE job_id = $1")
            .bind(fx.job_id)
            .fetch_one(&fx.e.owner)
            .await
            .unwrap();
    let rev_before: i64 = sqlx::query_scalar("SELECT draft_rev FROM jobs WHERE id = $1")
        .bind(fx.job_id)
        .fetch_one(&fx.e.owner)
        .await
        .unwrap();

    let (s, b) = accept(&fx.e, proposal, &fx.jd).await;
    assert_eq!(s, StatusCode::OK, "{b}");
    assert_eq!(b["proposal"]["state"], json!("accepted"), "{b}");
    assert_eq!(b["proposal"]["accepted_by"], json!("u-jd"), "{b}");
    assert!(b["proposal"]["ledger_id"].is_null(), "{b}");
    let run_id = b["run_id"].as_i64().expect("run_id");
    assert_eq!(
        b["proposal"]["result"],
        json!({"run_id": run_id, "job_key": fx.job_key}),
        "{b}"
    );
    assert_eq!(b["run"]["id"], json!(run_id), "{b}");
    assert_eq!(b["run"]["scope"], json!("tenant"), "{b}");
    assert_eq!(b["run"]["job"], json!(fx.job_key), "{b}");
    assert_eq!(b["run"]["industry"], json!("retail"), "{b}");
    assert_eq!(b["run"]["department"], json!("customer_service"), "{b}");
    assert_eq!(b["run"]["status"], json!("running"), "{b}");
    assert_eq!(b["run"]["current_step"], json!("journey"), "{b}");
    let steps = b["run"]["steps"].as_array().expect("steps");
    assert_eq!(steps.len(), 6, "{steps:?}");
    assert_eq!(steps[0]["key"], json!("input"));
    assert_eq!(steps[0]["status"], json!("done"));
    assert_eq!(steps[1]["key"], json!("journey"));
    assert_eq!(steps[1]["status"], json!("current"));
    assert!(
        steps[2..].iter().all(|st| st["status"] == json!("todo")),
        "{steps:?}"
    );

    let (
        scope,
        job_id,
        job_key,
        funding,
        provider,
        status,
        current_step,
        description,
        started_by,
    ): (
        String,
        Option<Uuid>,
        String,
        String,
        Value,
        String,
        String,
        String,
        String,
    ) = sqlx::query_as(
        "SELECT scope, job_id, job_key, funding, provider, status, current_step, description, started_by \
           FROM generator_run WHERE id = $1",
    )
    .bind(run_id)
    .fetch_one(&fx.e.owner)
    .await
    .unwrap();
    assert_eq!(scope, "tenant");
    assert_eq!(job_id, Some(fx.job_id));
    assert_eq!(job_key, fx.job_key);
    assert_eq!(funding, "tenant_byo");
    assert_eq!(
        provider["provider_id"],
        json!(fx.provider.unwrap().to_string()),
        "{provider}"
    );
    assert_eq!(provider["model"], json!("gpt-test"), "{provider}");
    assert_eq!(provider["funding"], json!("tenant_byo"), "{provider}");
    assert!(
        provider.get("key").is_none() && provider.get("token").is_none(),
        "never a key: {provider}"
    );
    assert_eq!(status, "running");
    assert_eq!(current_step, "journey");
    assert_eq!(description, "Refine the customer service journey");
    assert_eq!(started_by, "u-jd");

    let step_rows: Vec<(String, String)> =
        sqlx::query_as("SELECT step, status FROM generator_step WHERE run_id = $1 ORDER BY ord")
            .bind(run_id)
            .fetch_all(&fx.e.owner)
            .await
            .unwrap();
    assert_eq!(step_rows.len(), 6);
    assert_eq!(step_rows[0], ("input".to_string(), "done".to_string()));
    assert_eq!(step_rows[1], ("journey".to_string(), "current".to_string()));

    let audit_details: Value = sqlx::query_scalar(
        "SELECT details FROM audit_event \
          WHERE tenant_id = $1 AND action = 'generator.start' AND job = $2 \
          ORDER BY id DESC LIMIT 1",
    )
    .bind(fx.tenant)
    .bind(&fx.job_key)
    .fetch_one(&fx.e.owner)
    .await
    .unwrap();
    assert_eq!(audit_details["run"], json!(run_id), "{audit_details}");
    assert_eq!(
        audit_details["result"]["scope"],
        json!("tenant"),
        "{audit_details}"
    );
    assert_eq!(
        audit_details["result"]["department"],
        json!("customer_service"),
        "{audit_details}"
    );

    // no design write from the accept
    let ledger_after: i64 =
        sqlx::query_scalar("SELECT count(*) FROM draft_ledger WHERE job_id = $1")
            .bind(fx.job_id)
            .fetch_one(&fx.e.owner)
            .await
            .unwrap();
    assert_eq!(
        ledger_after, ledger_before,
        "journey accept writes no draft_ledger"
    );
    let rev_after: i64 = sqlx::query_scalar("SELECT draft_rev FROM jobs WHERE id = $1")
        .bind(fx.job_id)
        .fetch_one(&fx.e.owner)
        .await
        .unwrap();
    assert_eq!(
        rev_after, rev_before,
        "journey accept leaves draft_rev unchanged"
    );

    // double accept refused and exactly one run
    let (s, b) = accept(&fx.e, proposal, &fx.jd).await;
    assert_eq!(s, StatusCode::CONFLICT, "{b}");
    assert_eq!(b["error"]["code"], json!("proposal_not_open"), "{b}");
    let runs: i64 = sqlx::query_scalar("SELECT count(*) FROM generator_run WHERE tenant_id = $1")
        .bind(fx.tenant)
        .fetch_one(&fx.e.owner)
        .await
        .unwrap();
    assert_eq!(runs, 1, "exactly one generator run");

    // a tenant_admin holds every role (D127) and may also accept a journey_draft
    let admin = person("u-admin", &[]);
    let second = insert_proposal_row(
        &fx.e,
        fx.tenant,
        session,
        Some(fx.job_id),
        "journey_draft",
        "journey",
        "J4",
        "activity",
        &payload,
    )
    .await;
    let (s, b) = accept(&fx.e, second, &admin).await;
    assert_eq!(s, StatusCode::OK, "{b}");
    assert_eq!(b["proposal"]["state"], json!("accepted"), "{b}");
    assert_eq!(b["proposal"]["accepted_by"], json!("u-admin"), "{b}");
}

/// E2: without a bound tenant generator provider the accept is 409 `generator_provider_missing`;
/// the transaction rolls back: proposal stays open, no run and no generator.start audit row.
#[tokio::test]
async fn journey_draft_accept_without_generator_provider_keeps_proposal_open() {
    let fx = journey_fixture(false).await;
    let session = insert_session_row(&fx.e, fx.tenant, "u-admin", "review", None).await;
    let payload = json!({
        "job_key": fx.job_key,
        "job_label": fx.job_label,
        "department": "customer_service",
        "description": "x",
    });
    let proposal = insert_proposal_row(
        &fx.e,
        fx.tenant,
        session,
        Some(fx.job_id),
        "journey_draft",
        "journey",
        "J4",
        "activity",
        &payload,
    )
    .await;
    let (s, b) = accept(&fx.e, proposal, &fx.jd).await;
    assert_eq!(s, StatusCode::CONFLICT, "{b}");
    assert_eq!(
        b["error"]["code"],
        json!("generator_provider_missing"),
        "{b}"
    );
    let state: String = sqlx::query_scalar("SELECT state FROM authoring_proposal WHERE id = $1")
        .bind(proposal)
        .fetch_one(&fx.e.owner)
        .await
        .unwrap();
    assert_eq!(state, "open", "a failed accept keeps the proposal open");
    let runs: i64 = sqlx::query_scalar("SELECT count(*) FROM generator_run WHERE tenant_id = $1")
        .bind(fx.tenant)
        .fetch_one(&fx.e.owner)
        .await
        .unwrap();
    assert_eq!(runs, 0, "no run was written");
    let audits: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM audit_event WHERE tenant_id = $1 AND action = 'generator.start'",
    )
    .bind(fx.tenant)
    .fetch_one(&fx.e.owner)
    .await
    .unwrap();
    assert_eq!(audits, 0, "no generator.start audit row");
}

/// E2: a journey_draft accept needs a job: NULL job_id is 422 `proposal_missing_job`; an archived
/// job is 404 `job_not_found`.
#[tokio::test]
async fn journey_draft_accept_requires_an_active_job() {
    let fx = journey_fixture(false).await;
    let session = insert_session_row(&fx.e, fx.tenant, "u-admin", "review", None).await;
    let no_job = insert_proposal_row(
        &fx.e,
        fx.tenant,
        session,
        None,
        "journey_draft",
        "journey",
        "J4",
        "activity",
        &json!({"description": "x"}),
    )
    .await;
    let (s, b) = accept(&fx.e, no_job, &fx.jd).await;
    assert_eq!(s, StatusCode::UNPROCESSABLE_ENTITY, "{b}");
    assert_eq!(b["error"]["code"], json!("proposal_missing_job"), "{b}");

    sqlx::query("UPDATE jobs SET status = 'archived', archived_at = now() WHERE id = $1")
        .bind(fx.job_id)
        .execute(&fx.e.owner)
        .await
        .unwrap();
    let archived = insert_proposal_row(
        &fx.e,
        fx.tenant,
        session,
        Some(fx.job_id),
        "journey_draft",
        "journey",
        "J4",
        "activity",
        &json!({"department": "customer_service", "description": "x"}),
    )
    .await;
    let (s, b) = accept(&fx.e, archived, &fx.jd).await;
    assert_eq!(s, StatusCode::NOT_FOUND, "{b}");
    assert_eq!(b["error"]["code"], json!("job_not_found"), "{b}");
}

/// E2: draft_proposal(existing job) emits one journey_draft (after selection); a second draft for the
/// same session/job does not duplicate the open journey_draft; accepting it starts a tenant run.
#[tokio::test]
async fn draft_proposal_existing_job_emits_journey_draft_and_accept_starts_run() {
    let fx = journey_fixture(true).await;
    let session = insert_session_row(&fx.e, fx.tenant, "u-admin", "review", None).await;
    let session_model = {
        let mut tx = begin_scoped(&fx.e.state.db, fx.tenant).await.unwrap();
        let s = store::get_session(&mut tx, session).await.unwrap();
        tx.commit().await.unwrap();
        s
    };
    let t = tenant_ctx(fx.tenant, "u-admin");
    let proposals = draft_proposal(
        &fx.e.state.db,
        &fx.e.state,
        &t,
        &session_model,
        "Refine journey for returns",
        &[],
        Some(("retail", "customer_service")),
        Some(fx.job_key.as_str()),
    )
    .await
    .expect("existing-job proposals are drafted");
    assert_eq!(proposals[0].kind, "selection");
    let jp = proposals
        .iter()
        .find(|p| p.kind == "journey_draft")
        .expect("a journey_draft proposal is drafted");
    assert_eq!(jp.job_id, Some(fx.job_id));
    assert_eq!(jp.area, "journey");
    assert_eq!(jp.page, "J4");
    assert_eq!(jp.target_kind, "activity");
    assert_eq!(jp.payload["job_key"], json!(fx.job_key), "{}", jp.payload);
    assert_eq!(
        jp.payload["department"],
        json!("customer_service"),
        "{}",
        jp.payload
    );
    let desc = jp.payload["description"].as_str().expect("description");
    assert!(desc.starts_with("Refine journey for returns"), "{desc}");
    assert!(desc.contains("admin picked"), "{desc}");
    assert!(desc.chars().count() <= 4000, "{desc}");

    // a second draft reuses the open journey_draft (no duplicate row)
    let again = draft_proposal(
        &fx.e.state.db,
        &fx.e.state,
        &t,
        &session_model,
        "Again",
        &[],
        Some(("retail", "customer_service")),
        Some(fx.job_key.as_str()),
    )
    .await
    .expect("second draft");
    assert!(
        again.iter().all(|p| p.kind != "journey_draft"),
        "an existing open journey_draft is not duplicated: {:?}",
        again.iter().map(|p| p.kind.as_str()).collect::<Vec<_>>()
    );
    let count: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM authoring_proposal \
          WHERE session_id = $1 AND job_id = $2 AND kind = 'journey_draft'",
    )
    .bind(session)
    .bind(fx.job_id)
    .fetch_one(&fx.e.owner)
    .await
    .unwrap();
    assert_eq!(count, 1, "one journey_draft row");

    let (s, b) = accept(&fx.e, jp.id, &fx.jd).await;
    assert_eq!(s, StatusCode::OK, "{b}");
    assert_eq!(b["proposal"]["state"], json!("accepted"), "{b}");
    assert_eq!(b["run"]["job"], json!(fx.job_key), "{b}");
    let run_id = b["run_id"].as_i64().expect("run id");
    assert_eq!(b["proposal"]["result"]["run_id"], json!(run_id));
    let job_on_run: Option<Uuid> =
        sqlx::query_scalar("SELECT job_id FROM generator_run WHERE id = $1")
            .bind(run_id)
            .fetch_one(&fx.e.owner)
            .await
            .unwrap();
    assert_eq!(job_on_run, Some(fx.job_id));
}

/// E2/ja-files.3: the journey_draft description is the generator instruction text and excludes
/// document passages; the stored evidence payload still carries the passage evidence.
#[tokio::test]
async fn journey_draft_description_excludes_document_passages() {
    let e = common::env().await;
    let f = design_contract::new_job(&e).await;
    let session = insert_session_row(&e, f.tenant, "u-admin", "review", None).await;
    let model = session_model(&e, f.tenant, session).await;
    let t = tenant_ctx(f.tenant, "u-admin");
    let marker = "PASSAGE-ONLY-MARKER refund within 14 days";
    let artifacts = vec![artifact_with_passages(
        f.tenant,
        session,
        0,
        vec![marker.to_string()],
    )];
    let proposals = draft_proposal(
        &e.state.db,
        &e.state,
        &t,
        &model,
        "Review the refund journey",
        &artifacts,
        Some(("retail", "customer_service")),
        Some(f.job.job_key.as_str()),
    )
    .await
    .expect("existing-job proposals are drafted");
    let jp = proposals
        .iter()
        .find(|p| p.kind == "journey_draft")
        .expect("a journey_draft proposal is drafted");
    let desc = jp.payload["description"].as_str().expect("description");
    assert!(
        desc.contains("Review the refund journey"),
        "the admin request is in the description: {desc}"
    );
    assert!(
        !desc.contains("PASSAGE-ONLY-MARKER"),
        "document passages are not in the generator instruction text: {desc}"
    );
    let evidence = jp.payload["evidence"].as_array().expect("evidence array");
    assert!(
        evidence.iter().any(|ev| ev["kind"] == json!("passage")
            && ev["quote"]
                .as_str()
                .is_some_and(|q| q.contains("PASSAGE-ONLY-MARKER"))),
        "the stored evidence payload still carries the passage: {evidence:?}"
    );
}

/// `POST /api/authoring/sessions/{id}/proposals`: blank candidate -> 422 `invalid_candidate`; a valid
/// admin-picked pair -> 200 `{proposal, session}` with one new `create_job` proposal and no classifier call.
#[tokio::test]
async fn draft_proposal_route_requires_candidate_and_returns_proposal() {
    let e = common::env().await;
    let tenant = Uuid::new_v4();
    insert_tenant(&e.owner, tenant, &format!("S4 route {tenant}")).await;
    insert_user(&e.owner, "u-admin", tenant, "tenant_admin").await;
    sqlx::query(
        "UPDATE tenants SET industry = 'retail', departments = $2, region = NULL, languages = $3 WHERE id = $1",
    )
    .bind(tenant)
    .bind(vec![DEPARTMENT_LAYER.to_string()])
    .bind(vec!["en".to_string()])
    .execute(&e.owner)
    .await
    .unwrap();
    let tok = person("u-admin", &[]);
    let (s, b) = send(
        &e.app,
        req(
            "POST",
            "/api/authoring/sessions",
            Some(&tok),
            json!({"title": "S4 route", "scope": "create"}),
        ),
    )
    .await;
    assert_eq!(s, StatusCode::CREATED, "{b}");
    let session_id = b["id"].as_str().expect("session id").to_string();
    let uri = format!("/api/authoring/sessions/{session_id}/proposals");

    let (s, b) = send(
        &e.app,
        req(
            "POST",
            &uri,
            Some(&tok),
            json!({"industry": " ", "department": "customer_service"}),
        ),
    )
    .await;
    assert_eq!(s, StatusCode::UNPROCESSABLE_ENTITY, "{b}");
    assert_eq!(b["error"]["code"], json!("invalid_candidate"), "{b}");

    // RL6: a well-formed but unknown pair is refused invalid_candidate (never falls through)
    for (industry, department) in [
        ("bogus", "customer_service"),
        ("retail", "not_a_department"),
    ] {
        let (s, b) = send(
            &e.app,
            req(
                "POST",
                &uri,
                Some(&tok),
                json!({"industry": industry, "department": department}),
            ),
        )
        .await;
        assert_eq!(s, StatusCode::UNPROCESSABLE_ENTITY, "{b}");
        assert_eq!(b["error"]["code"], json!("invalid_candidate"), "{b}");
    }

    let (s, b) = send(
        &e.app,
        req(
            "POST",
            &uri,
            Some(&tok),
            json!({"industry": "retail", "department": "customer_service"}),
        ),
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{b}");
    assert_eq!(b["proposal"]["kind"], json!("create_job"), "{b}");
    assert_eq!(b["proposal"]["state"], json!("open"), "{b}");
    assert_eq!(
        b["proposal"]["payload"]["selection"]["industry"],
        json!("retail"),
        "{b}"
    );
    assert_eq!(b["session"]["session"]["id"], json!(session_id), "{b}");
    assert_eq!(
        b["session"]["proposals"].as_array().map(Vec::len),
        Some(1),
        "{b}"
    );
}

/// Create one more retail department through the platform's super_admin routes (head + a row + tag), so
/// it is a real selection option.
async fn add_retail_department(e: &TestEnv, department: &str, label: &str) {
    let (s, b) = sa(
        e,
        "POST",
        "/api/layers",
        json!({
            "scope": "industry_dept",
            "industry": "retail",
            "department": department,
            "label": label,
        }),
    )
    .await;
    assert_eq!(s, StatusCode::CREATED, "create department layer: {b}");
    let layer_id = b["id"].as_str().expect("layer id").to_string();
    let (s, b) = sa(
        e,
        "POST",
        &format!("/api/layers/{layer_id}/rows"),
        json!({
            "kind": "job_setting",
            "key": "department_default",
            "op": "add",
            "fields": {"label": format!("{label} default")},
        }),
    )
    .await;
    assert_eq!(s, StatusCode::CREATED, "{b}");
    tag(e, &format!("industry_dept/retail/{department}")).await;
}

async fn session_model(
    e: &TestEnv,
    tenant: Uuid,
    session: Uuid,
) -> agent_api::authoring::types::AuthoringSession {
    let mut tx = begin_scoped(&e.state.db, tenant).await.unwrap();
    let s = store::get_session(&mut tx, session).await.unwrap();
    tx.commit().await.unwrap();
    s
}

/// RM5: POST .../proposals takes the session turn slot (409 `turn_in_progress` when busy, released
/// afterwards) and returns the existing open `create_job` proposal for the same pair instead of rows of
/// duplicates.
#[tokio::test]
async fn draft_proposal_route_turn_lock_and_dedupe() {
    let e = common::env().await;
    let tenant = Uuid::now_v7();
    insert_tenant(&e.owner, tenant, &format!("S4 dedupe {tenant}")).await;
    common::licence_active(&e.owner, tenant).await;
    insert_user(&e.owner, "u-admin", tenant, "tenant_admin").await;
    sqlx::query(
        "UPDATE tenants SET industry = 'retail', departments = $2, region = NULL, languages = $3 WHERE id = $1",
    )
    .bind(tenant)
    .bind(vec![DEPARTMENT_LAYER.to_string()])
    .bind(vec!["en".to_string()])
    .execute(&e.owner)
    .await
    .unwrap();
    let tok = person("u-admin", &[]);
    let (s, b) = send(
        &e.app,
        req(
            "POST",
            "/api/authoring/sessions",
            Some(&tok),
            json!({"title": "dedupe", "scope": "create"}),
        ),
    )
    .await;
    assert_eq!(s, StatusCode::CREATED, "{b}");
    let session_id: Uuid = b["id"].as_str().unwrap().parse().unwrap();
    let uri = format!("/api/authoring/sessions/{session_id}/proposals");
    let body = json!({"industry": "retail", "department": "customer_service"});

    let (s, b) = send(&e.app, req("POST", &uri, Some(&tok), body.clone())).await;
    assert_eq!(s, StatusCode::OK, "{b}");
    let first = b["proposal"]["id"].as_str().unwrap().to_string();
    assert_eq!(b["proposal"]["kind"], json!("create_job"), "{b}");

    let (s, b) = send(&e.app, req("POST", &uri, Some(&tok), body.clone())).await;
    assert_eq!(s, StatusCode::OK, "{b}");
    assert_eq!(
        b["proposal"]["id"],
        json!(first),
        "a repeat pick returns the same open proposal: {b}"
    );
    let rows: i64 =
        sqlx::query_scalar("SELECT count(*) FROM authoring_proposal WHERE session_id = $1")
            .bind(session_id)
            .fetch_one(&e.owner)
            .await
            .unwrap();
    assert_eq!(rows, 1, "one proposal row, no duplicate");

    let (started, token): (Option<chrono::DateTime<chrono::Utc>>, Option<Uuid>) =
        sqlx::query_as("SELECT turn_started_at, turn_token FROM authoring_session WHERE id = $1")
            .bind(session_id)
            .fetch_one(&e.owner)
            .await
            .unwrap();
    assert!(
        started.is_none() && token.is_none(),
        "the turn slot is released after the request"
    );

    // a busy turn refuses the draft route with 409 turn_in_progress
    sqlx::query(
        "UPDATE authoring_session SET turn_started_at = now(), turn_token = $2 WHERE id = $1",
    )
    .bind(session_id)
    .bind(Uuid::now_v7())
    .execute(&e.owner)
    .await
    .unwrap();
    let (s, b) = send(&e.app, req("POST", &uri, Some(&tok), body.clone())).await;
    assert_eq!(s, StatusCode::CONFLICT, "{b}");
    assert_eq!(b["error"]["code"], json!("turn_in_progress"), "{b}");
    let rows_after: i64 =
        sqlx::query_scalar("SELECT count(*) FROM authoring_proposal WHERE session_id = $1")
            .bind(session_id)
            .fetch_one(&e.owner)
            .await
            .unwrap();
    assert_eq!(rows_after, 1, "a busy session drafts nothing");
}

/// RM5: an open `selection` proposal in a create session does not shadow the dedupe of the open
/// `create_job` proposal for the same pair: the repeat pick returns that create_job row.
#[tokio::test]
async fn draft_proposal_route_create_job_dedupe_returns_create_job_not_selection() {
    let e = common::env().await;
    let tenant = Uuid::now_v7();
    insert_tenant(&e.owner, tenant, &format!("S4 dedupe kind {tenant}")).await;
    common::licence_active(&e.owner, tenant).await;
    insert_user(&e.owner, "u-admin", tenant, "tenant_admin").await;
    sqlx::query(
        "UPDATE tenants SET industry = 'retail', departments = $2, region = NULL, languages = $3 WHERE id = $1",
    )
    .bind(tenant)
    .bind(vec![DEPARTMENT_LAYER.to_string()])
    .bind(vec!["en".to_string()])
    .execute(&e.owner)
    .await
    .unwrap();
    let tok = person("u-admin", &[]);
    let (s, b) = send(
        &e.app,
        req(
            "POST",
            "/api/authoring/sessions",
            Some(&tok),
            json!({"title": "dedupe kind", "scope": "create"}),
        ),
    )
    .await;
    assert_eq!(s, StatusCode::CREATED, "{b}");
    let session_id: Uuid = b["id"].as_str().unwrap().parse().unwrap();
    let uri = format!("/api/authoring/sessions/{session_id}/proposals");
    let body = json!({"industry": "retail", "department": "customer_service"});
    let (s, b) = send(&e.app, req("POST", &uri, Some(&tok), body.clone())).await;
    assert_eq!(s, StatusCode::OK, "{b}");
    let create_id = b["proposal"]["id"].as_str().unwrap().to_string();
    assert_eq!(b["proposal"]["kind"], json!("create_job"), "{b}");

    // seed an open selection proposal for some job in the same create session
    let selection_id = insert_proposal_row(
        &e,
        tenant,
        session_id,
        None,
        "selection",
        "release",
        "J14",
        "selection",
        &json!({
            "job_key": "some_job",
            "selection": {
                "profile": "retail_ecommerce",
                "industry": "retail",
                "departments": [DEPARTMENT_LAYER],
            },
        }),
    )
    .await;

    let (s, b) = send(&e.app, req("POST", &uri, Some(&tok), body.clone())).await;
    assert_eq!(s, StatusCode::OK, "{b}");
    assert_eq!(
        b["proposal"]["id"],
        json!(create_id),
        "the open create_job is returned, not the selection proposal: {b}"
    );
    assert_eq!(b["proposal"]["kind"], json!("create_job"), "{b}");
    let selection_id = selection_id.to_string();
    assert_ne!(b["proposal"]["id"], json!(selection_id), "{b}");
    let open: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM authoring_proposal WHERE session_id = $1 AND state = 'open'",
    )
    .bind(session_id)
    .fetch_one(&e.owner)
    .await
    .unwrap();
    assert_eq!(
        open, 2,
        "the selection row is untouched and no duplicate create_job row is added"
    );
}

/// RM5 (direct call): draft_proposal dedupes open proposals for the same session/pair — a second
/// create_job draft inserts no new row and returns no newly inserted proposal.
#[tokio::test]
async fn draft_proposal_dedupes_open_create_job_proposal() {
    let e = common::env().await;
    let tenant = Uuid::now_v7();
    insert_tenant(&e.owner, tenant, &format!("S4 dedupe direct {tenant}")).await;
    common::licence_active(&e.owner, tenant).await;
    insert_user(&e.owner, "u-admin", tenant, "tenant_admin").await;
    sqlx::query(
        "UPDATE tenants SET industry = 'retail', departments = $2, region = NULL, languages = $3 WHERE id = $1",
    )
    .bind(tenant)
    .bind(vec![DEPARTMENT_LAYER.to_string()])
    .bind(vec!["en".to_string()])
    .execute(&e.owner)
    .await
    .unwrap();
    let session = insert_session_row(&e, tenant, "u-admin", "create", None).await;
    let model = session_model(&e, tenant, session).await;
    let t = tenant_ctx(tenant, "u-admin");
    let first = draft_proposal(
        &e.state.db,
        &e.state,
        &t,
        &model,
        "Make a job",
        &[],
        Some(("retail", "customer_service")),
        None,
    )
    .await
    .expect("first create_job draft");
    assert_eq!(
        first.iter().filter(|p| p.kind == "create_job").count(),
        1,
        "one create_job proposal drafted"
    );
    let again = draft_proposal(
        &e.state.db,
        &e.state,
        &t,
        &model,
        "Make a job",
        &[],
        Some(("retail", "customer_service")),
        None,
    )
    .await
    .expect("second create_job draft");
    assert!(
        again.is_empty(),
        "the second call returns no newly inserted proposals: {:?}",
        again.iter().map(|p| p.kind.as_str()).collect::<Vec<_>>()
    );
    let rows: i64 =
        sqlx::query_scalar("SELECT count(*) FROM authoring_proposal WHERE session_id = $1")
            .bind(session)
            .fetch_one(&e.owner)
            .await
            .unwrap();
    assert_eq!(rows, 1, "exactly one open create_job proposal row");
    let open: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM authoring_proposal \
          WHERE session_id = $1 AND kind = 'create_job' AND state = 'open'",
    )
    .bind(session)
    .fetch_one(&e.owner)
    .await
    .unwrap();
    assert_eq!(open, 1, "one open create_job proposal");
}

/// RM5 (direct call, existing job): a second draft for the same session/job inserts no duplicate
/// open selection, knowledge_kind or journey_draft row and returns no newly inserted proposal.
#[tokio::test]
async fn draft_proposal_dedupes_open_existing_job_proposals() {
    let e = common::env().await;
    let f = design_contract::new_job(&e).await;
    insert_user(&e.owner, "u-admin", f.tenant, "tenant_admin").await;
    sqlx::query(
        "UPDATE tenants SET industry = 'retail', departments = $2, region = 'eu', languages = $3 WHERE id = $1",
    )
    .bind(f.tenant)
    .bind(vec![DEPARTMENT_LAYER.to_string()])
    .bind(vec!["en".to_string()])
    .execute(&e.owner)
    .await
    .unwrap();
    let session = insert_session_row(&e, f.tenant, "u-admin", "review", None).await;
    let model = session_model(&e, f.tenant, session).await;
    let t = tenant_ctx(f.tenant, "u-admin");
    let first = draft_proposal(
        &e.state.db,
        &e.state,
        &t,
        &model,
        "Review the job",
        &[],
        Some(("retail", "customer_service")),
        Some(f.job.job_key.as_str()),
    )
    .await
    .expect("first existing-job draft");
    assert!(
        first.iter().any(|p| p.kind == "selection"),
        "a selection proposal is drafted"
    );
    let snapshot: Vec<(String, String, i64)> = sqlx::query_as(
        "SELECT kind, target_kind, count(*) FROM authoring_proposal \
          WHERE session_id = $1 AND state = 'open' \
          GROUP BY kind, target_kind ORDER BY kind, target_kind",
    )
    .bind(session)
    .fetch_all(&e.owner)
    .await
    .unwrap();
    let again = draft_proposal(
        &e.state.db,
        &e.state,
        &t,
        &model,
        "Review the job",
        &[],
        Some(("retail", "customer_service")),
        Some(f.job.job_key.as_str()),
    )
    .await
    .expect("second existing-job draft");
    assert!(
        again.is_empty(),
        "the second call returns no newly inserted proposals: {:?}",
        again.iter().map(|p| p.kind.as_str()).collect::<Vec<_>>()
    );
    let after: Vec<(String, String, i64)> = sqlx::query_as(
        "SELECT kind, target_kind, count(*) FROM authoring_proposal \
          WHERE session_id = $1 AND state = 'open' \
          GROUP BY kind, target_kind ORDER BY kind, target_kind",
    )
    .bind(session)
    .fetch_all(&e.owner)
    .await
    .unwrap();
    assert_eq!(after, snapshot, "no open proposal row is duplicated");
    assert!(
        snapshot.iter().all(|(_, _, n)| *n == 1),
        "at most one open proposal per kind/target: {snapshot:?}"
    );
}

/// G1: a review-scope session requires `job` (422 `job_required_for_review`) and targets it (selection,
/// knowledge kinds, journey_draft — never create_job); a create-scope session ignores `job` and drafts
/// create_job.
#[tokio::test]
async fn draft_proposal_route_review_scope_requires_job_and_targets_it() {
    let e = common::env().await;
    let f = design_contract::new_job(&e).await;
    insert_user(&e.owner, "u-admin", f.tenant, "tenant_admin").await;
    let tok = person("u-admin", &[]);

    let (s, b) = send(
        &e.app,
        req(
            "POST",
            "/api/authoring/sessions",
            Some(&tok),
            json!({"title": "review", "scope": "review"}),
        ),
    )
    .await;
    assert_eq!(s, StatusCode::CREATED, "{b}");
    let review_id = b["id"].as_str().expect("session id").to_string();
    let review_uri = format!("/api/authoring/sessions/{review_id}/proposals");

    let (s, b) = send(
        &e.app,
        req(
            "POST",
            &review_uri,
            Some(&tok),
            json!({"industry": "retail", "department": "customer_service"}),
        ),
    )
    .await;
    assert_eq!(s, StatusCode::UNPROCESSABLE_ENTITY, "{b}");
    assert_eq!(b["error"]["code"], json!("job_required_for_review"), "{b}");

    let (s, b) = send(
        &e.app,
        req(
            "POST",
            &review_uri,
            Some(&tok),
            json!({"industry": "retail", "department": "customer_service", "job": "no_such_job"}),
        ),
    )
    .await;
    assert_eq!(s, StatusCode::UNPROCESSABLE_ENTITY, "{b}");
    assert_eq!(b["error"]["code"], json!("unknown_job"), "{b}");

    let (s, b) = send(
        &e.app,
        req(
            "POST",
            &review_uri,
            Some(&tok),
            json!({
                "industry": "retail",
                "department": "customer_service",
                "job": f.job.job_key,
            }),
        ),
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{b}");
    assert_eq!(b["proposal"]["kind"], json!("selection"), "{b}");
    assert_eq!(b["proposal"]["job_id"], json!(f.job.job_id), "{b}");
    let kinds: Vec<&str> = b["session"]["proposals"]
        .as_array()
        .expect("proposals")
        .iter()
        .map(|p| p["kind"].as_str().unwrap_or(""))
        .collect();
    assert!(kinds.contains(&"selection"), "{kinds:?}");
    assert!(kinds.contains(&"journey_draft"), "{kinds:?}");
    assert!(
        !kinds.contains(&"create_job"),
        "a review pick never drafts create_job: {kinds:?}"
    );
    assert!(
        b["session"]["proposals"]
            .as_array()
            .unwrap()
            .iter()
            .all(|p| p["job_id"] == json!(f.job.job_id)),
        "{b}"
    );

    // a review pick may name only the job: the pair is derived from the job's current selection
    let (s, b) = send(
        &e.app,
        req(
            "POST",
            "/api/authoring/sessions",
            Some(&tok),
            json!({"title": "review-only-job", "scope": "review"}),
        ),
    )
    .await;
    assert_eq!(s, StatusCode::CREATED, "{b}");
    let review_only = b["id"].as_str().expect("session id").to_string();
    let (s, b) = send(
        &e.app,
        req(
            "POST",
            &format!("/api/authoring/sessions/{review_only}/proposals"),
            Some(&tok),
            json!({"job": f.job.job_key}),
        ),
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{b}");
    assert_eq!(b["proposal"]["kind"], json!("selection"), "{b}");
    assert_eq!(b["proposal"]["job_id"], json!(f.job.job_id), "{b}");

    // create scope ignores `job` and drafts create_job
    let (s, b) = send(
        &e.app,
        req(
            "POST",
            "/api/authoring/sessions",
            Some(&tok),
            json!({"title": "create", "scope": "create"}),
        ),
    )
    .await;
    assert_eq!(s, StatusCode::CREATED, "{b}");
    let create_id = b["id"].as_str().expect("session id").to_string();
    let create_uri = format!("/api/authoring/sessions/{create_id}/proposals");
    let (s, b) = send(
        &e.app,
        req(
            "POST",
            &create_uri,
            Some(&tok),
            json!({
                "industry": "retail",
                "department": "customer_service",
                "job": f.job.job_key,
            }),
        ),
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{b}");
    assert_eq!(b["proposal"]["kind"], json!("create_job"), "{b}");
    assert!(b["proposal"]["job_id"].is_null(), "{b}");
}

/// G1 (review pair provenance): a review pick with only `{job}` iterates the job's selection
/// departments in order and skips one that merely parses (`industry_dept/retail/retired_dept`) for
/// the first valid platform pair (`industry_dept/retail/customer_service`): the route answers 200
/// (not 422 `invalid_candidate`) and drafts the selection proposal for the valid department.
#[tokio::test]
async fn review_scope_review_pair_skips_an_unusable_department() {
    let e = common::env().await;
    let f = design_contract::new_job(&e).await;
    insert_user(&e.owner, "u-admin", f.tenant, "tenant_admin").await;
    let tok = person("u-admin", &[]);
    let selection = json!({
        "profile": "retail_ecommerce",
        "industry": "retail",
        "departments": [
            "industry_dept/retail/retired_dept",
            "industry_dept/retail/customer_service",
        ],
    });
    sqlx::query("UPDATE job_target SET selection = $2 WHERE job_id = $1")
        .bind(f.job.job_id)
        .bind(&selection)
        .execute(&e.owner)
        .await
        .unwrap();

    let (s, b) = send(
        &e.app,
        req(
            "POST",
            "/api/authoring/sessions",
            Some(&tok),
            json!({"title": "review-pair", "scope": "review"}),
        ),
    )
    .await;
    assert_eq!(s, StatusCode::CREATED, "{b}");
    let review_id = b["id"].as_str().expect("session id").to_string();
    let (s, b) = send(
        &e.app,
        req(
            "POST",
            &format!("/api/authoring/sessions/{review_id}/proposals"),
            Some(&tok),
            json!({"job": f.job.job_key}),
        ),
    )
    .await;
    assert_eq!(
        s,
        StatusCode::OK,
        "the unusable first department is skipped for the valid pair: {b}"
    );
    assert_eq!(b["proposal"]["kind"], json!("selection"), "{b}");
    assert_eq!(b["proposal"]["job_id"], json!(f.job.job_id), "{b}");
    let payload = &b["proposal"]["payload"];
    let departments = payload["selection"]["departments"]
        .as_array()
        .expect("selection.departments");
    assert!(
        departments
            .iter()
            .any(|d| d.as_str() == Some(DEPARTMENT_LAYER)),
        "{payload}"
    );
    let suggestions = payload["suggestions"].as_array().expect("suggestions");
    let dept_suggestion = suggestions
        .iter()
        .find(|s| s["field"] == json!("selection.departments"))
        .expect("selection.departments suggestion");
    let evidence = dept_suggestion["evidence"]
        .as_array()
        .expect("selection.departments evidence");
    assert!(
        evidence
            .iter()
            .any(|ev| ev["kind"] == json!("layer_key") && ev["quote"] == json!(DEPARTMENT_LAYER)),
        "the valid department is the chosen pair: {dept_suggestion}"
    );
    assert!(
        evidence.iter().any(|ev| ev["kind"] == json!("request")
            && ev["quote"] == json!("admin picked industry=retail department=customer_service")),
        "the admin pick names the valid department, not the stale one: {dept_suggestion}"
    );
    assert!(
        !evidence
            .iter()
            .any(|ev| ev["quote"] == json!("industry_dept/retail/retired_dept")),
        "the stale department is never the chosen pair: {dept_suggestion}"
    );
}

/// G1: a create-scope pick that names only a job (no industry/department) is refused 422
/// `invalid_candidate` and drafts no proposal row — the job's selection pair is a review-scope
/// convenience only.
#[tokio::test]
async fn create_scope_job_only_pick_is_invalid_candidate_and_drafts_nothing() {
    let e = common::env().await;
    let f = design_contract::new_job(&e).await;
    insert_user(&e.owner, "u-admin", f.tenant, "tenant_admin").await;
    let tok = person("u-admin", &[]);
    let (s, b) = send(
        &e.app,
        req(
            "POST",
            "/api/authoring/sessions",
            Some(&tok),
            json!({"title": "create-only-job", "scope": "create"}),
        ),
    )
    .await;
    assert_eq!(s, StatusCode::CREATED, "{b}");
    let session_id: Uuid = b["id"].as_str().unwrap().parse().unwrap();
    let (s, b) = send(
        &e.app,
        req(
            "POST",
            &format!("/api/authoring/sessions/{session_id}/proposals"),
            Some(&tok),
            json!({"job": f.job.job_key}),
        ),
    )
    .await;
    assert_eq!(s, StatusCode::UNPROCESSABLE_ENTITY, "{b}");
    assert_eq!(b["error"]["code"], json!("invalid_candidate"), "{b}");
    let rows: i64 =
        sqlx::query_scalar("SELECT count(*) FROM authoring_proposal WHERE session_id = $1")
            .bind(session_id)
            .fetch_one(&e.owner)
            .await
            .unwrap();
    assert_eq!(rows, 0, "no proposal row is created for a refused pick");
}

fn artifact_with_passages(
    tenant: Uuid,
    session_id: Uuid,
    index: usize,
    passages: Vec<String>,
) -> AuthoringArtifact {
    let now = chrono::Utc::now();
    AuthoringArtifact {
        id: Uuid::now_v7(),
        tenant_id: tenant,
        session_id,
        file_name: format!("file_{index:02}.txt"),
        ext: "txt".into(),
        bytes: 128,
        content_type: Some("text/plain".into()),
        state: "stored".into(),
        strata_ingest_job_id: None,
        leaf_store_id: None,
        document_ids: vec![],
        topic_keys: vec![],
        passages: json!(passages),
        error: None,
        created_at: now,
        updated_at: now,
    }
}

/// Proposal evidence: document passages are capped at 30 entries (`MAX_PROPOSAL_EVIDENCE`), taken
/// round-robin across the session's artifacts so every artifact stays represented.
#[tokio::test]
async fn draft_proposal_evidence_is_capped() {
    let e = common::env().await;
    let tenant = Uuid::now_v7();
    insert_tenant(&e.owner, tenant, &format!("S4 evidence cap {tenant}")).await;
    common::licence_active(&e.owner, tenant).await;
    insert_user(&e.owner, "u-admin", tenant, "tenant_admin").await;
    sqlx::query(
        "UPDATE tenants SET industry = 'retail', departments = $2, region = NULL, languages = $3 WHERE id = $1",
    )
    .bind(tenant)
    .bind(vec![DEPARTMENT_LAYER.to_string()])
    .bind(vec!["en".to_string()])
    .execute(&e.owner)
    .await
    .unwrap();
    let session = insert_session_row(&e, tenant, "u-admin", "create", None).await;
    let model = session_model(&e, tenant, session).await;
    let t = tenant_ctx(tenant, "u-admin");
    let artifacts: Vec<AuthoringArtifact> = (0..2)
        .map(|a| {
            let passages: Vec<String> = (0..25).map(|p| format!("file {a} passage {p}")).collect();
            artifact_with_passages(tenant, session, a, passages)
        })
        .collect();
    let proposals = draft_proposal(
        &e.state.db,
        &e.state,
        &t,
        &model,
        "",
        &artifacts,
        Some(("retail", "customer_service")),
        None,
    )
    .await
    .expect("a proposal is drafted");
    let suggestions = proposals[0].payload["suggestions"]
        .as_array()
        .expect("suggestions");
    let dept = suggestions
        .iter()
        .find(|s| s["field"] == json!("selection.departments"))
        .expect("selection.departments suggestion");
    let passages: Vec<&Value> = dept["evidence"]
        .as_array()
        .expect("evidence array")
        .iter()
        .filter(|ev| ev["kind"] == json!("passage"))
        .collect();
    assert!(
        passages.len() <= 30,
        "artifact evidence is capped at 30 entries: {}",
        passages.len()
    );
    assert_eq!(
        passages.len(),
        30,
        "50 available passages are capped at 30: {}",
        passages.len()
    );
    let sources: Vec<&str> = passages
        .iter()
        .filter_map(|ev| ev["source"].as_str())
        .collect();
    assert!(
        sources.contains(&"file_00.txt") && sources.contains(&"file_01.txt"),
        "round-robin keeps passages from each artifact: {sources:?}"
    );
    assert_ne!(
        sources[0], sources[1],
        "round-robin interleaves artifacts: {sources:?}"
    );
    assert_eq!(
        sources.iter().filter(|s| **s == "file_00.txt").count(),
        15,
        "15 passages from each of the 2 artifacts: {sources:?}"
    );
    assert_eq!(
        sources.iter().filter(|s| **s == "file_01.txt").count(),
        15,
        "15 passages from each of the 2 artifacts: {sources:?}"
    );
}

/// RM6: accept checks the proposal state and the session's open blocking questions BEFORE the pack
/// listing prefetch: an open question refuses 409 `open_questions` (no strata call), a closed proposal
/// refuses 409 `proposal_not_open` first.
#[tokio::test]
async fn accept_checks_state_and_questions_before_pack_listing() {
    let e = common::env().await;
    let f = design_contract::new_job(&e).await;
    insert_user(&e.owner, "u-admin", f.tenant, "tenant_admin").await;
    insert_user(&e.owner, "u-jd", f.tenant, "job_designer").await;
    let jd = person("u-jd", &[]);
    let session = insert_session_row(&e, f.tenant, "u-admin", "review", None).await;

    let open = insert_proposal_row(
        &e,
        f.tenant,
        session,
        Some(f.job.job_id),
        "knowledge_kind",
        "knowledge",
        "J10",
        "support|policy.returns",
        &json!({"stage": "support", "kind": "policy.returns", "packs": ["care_pack@1"]}),
    )
    .await;
    sqlx::query(
        "INSERT INTO authoring_question (tenant_id, session_id, field, prompt, blocking) \
         VALUES ($1, $2, 'doubt', 'Is the pack right?', true)",
    )
    .bind(f.tenant)
    .bind(session)
    .execute(&e.owner)
    .await
    .unwrap();
    let (s, b) = accept(&e, open, &jd).await;
    assert_eq!(s, StatusCode::CONFLICT, "{b}");
    assert_eq!(b["error"]["code"], json!("open_questions"), "{b}");
    assert!(
        b["error"]["question_ids"]
            .as_array()
            .is_some_and(|q| q.len() == 1),
        "{b}"
    );
    let state: String = sqlx::query_scalar("SELECT state FROM authoring_proposal WHERE id = $1")
        .bind(open)
        .fetch_one(&e.owner)
        .await
        .unwrap();
    assert_eq!(state, "open");

    let closed = insert_proposal_row(
        &e,
        f.tenant,
        session,
        Some(f.job.job_id),
        "knowledge_kind",
        "knowledge",
        "J10",
        "support|policy.returns",
        &json!({"stage": "support", "kind": "policy.returns", "packs": ["care_pack@1"]}),
    )
    .await;
    sqlx::query(
        "UPDATE authoring_proposal SET state = 'accepted', accepted_by = 'u-jd', accepted_at = now() \
          WHERE id = $1",
    )
    .bind(closed)
    .execute(&e.owner)
    .await
    .unwrap();
    let (s, b) = accept(&e, closed, &jd).await;
    assert_eq!(s, StatusCode::CONFLICT, "{b}");
    assert_eq!(b["error"]["code"], json!("proposal_not_open"), "{b}");
}

/// RM7: two create_job proposals for the same department and no explicit key get the first and second
/// free keys (`customer_service`, `customer_service_2`), both accepted.
#[tokio::test]
async fn create_job_accept_chooses_distinct_free_keys() {
    let e = common::env().await;
    let tenant = Uuid::now_v7();
    insert_tenant(&e.owner, tenant, &format!("S4 keys {tenant}")).await;
    common::licence_active(&e.owner, tenant).await;
    insert_user(&e.owner, "u-admin", tenant, "tenant_admin").await;
    sqlx::query(
        "UPDATE tenants SET industry = 'retail', departments = $2, region = NULL, languages = $3 WHERE id = $1",
    )
    .bind(tenant)
    .bind(vec![DEPARTMENT_LAYER.to_string()])
    .bind(vec!["en".to_string()])
    .execute(&e.owner)
    .await
    .unwrap();
    let session = insert_session_row(&e, tenant, "u-admin", "create", None).await;
    let selection = json!({
        "profile": "retail_ecommerce",
        "industry": "retail",
        "departments": [DEPARTMENT_LAYER],
        "areas": ["order-support"],
        "dimensions": {"channel": ["chat"]},
        "region": null,
    });
    let payload = json!({"selection": selection, "label": "Customer service agent"});
    let first = insert_proposal_row(
        &e,
        tenant,
        session,
        None,
        "create_job",
        "jobs",
        "J1",
        "",
        &payload,
    )
    .await;
    let second = insert_proposal_row(
        &e,
        tenant,
        session,
        None,
        "create_job",
        "jobs",
        "J1",
        "",
        &payload,
    )
    .await;
    let tok = person("u-admin", &[]);
    let (s, b) = accept(&e, first, &tok).await;
    assert_eq!(s, StatusCode::OK, "{b}");
    assert_eq!(b["job"]["key"], json!("customer_service"), "{b}");
    let (s, b) = accept(&e, second, &tok).await;
    assert_eq!(s, StatusCode::OK, "{b}");
    assert_eq!(b["job"]["key"], json!("customer_service_2"), "{b}");
    let jobs: i64 = sqlx::query_scalar("SELECT count(*) FROM jobs WHERE tenant_id = $1")
        .bind(tenant)
        .fetch_one(&e.owner)
        .await
        .unwrap();
    assert_eq!(jobs, 2);
}

/// RM1: a selection proposal accepts against the draft-time `expected_updated_at` baseline; an
/// intervening job_target edit is refused 409 `selection_changed` and never overwritten.
#[tokio::test]
async fn selection_accept_refuses_stale_baseline() {
    let e = common::env().await;
    let f = design_contract::new_job(&e).await;
    // the job_target fixture row starts with a NULL timestamp; give it a real baseline
    sqlx::query(
        "UPDATE job_target SET updated_at = now(), updated_by = 'fixture' WHERE job_id = $1",
    )
    .bind(f.job.job_id)
    .execute(&e.owner)
    .await
    .unwrap();
    insert_user(&e.owner, "u-admin", f.tenant, "tenant_admin").await;
    sqlx::query(
        "UPDATE tenants SET industry = 'retail', departments = $2, region = 'eu', languages = $3 WHERE id = $1",
    )
    .bind(f.tenant)
    .bind(vec![DEPARTMENT_LAYER.to_string()])
    .bind(vec!["en".to_string()])
    .execute(&e.owner)
    .await
    .unwrap();
    let session = insert_session_row(&e, f.tenant, "u-admin", "review", None).await;
    let model = session_model(&e, f.tenant, session).await;
    let t = tenant_ctx(f.tenant, "u-admin");
    let proposals = draft_proposal(
        &e.state.db,
        &e.state,
        &t,
        &model,
        "",
        &[],
        Some(("retail", "customer_service")),
        Some(f.job.job_key.as_str()),
    )
    .await
    .expect("proposals are drafted");
    let sp = proposals
        .iter()
        .find(|p| p.kind == "selection")
        .expect("selection proposal");
    assert!(
        sp.payload["expected_updated_at"].is_string(),
        "{}",
        sp.payload
    );

    // an intervening edit after the draft
    let changed = json!({
        "profile": "retail_ecommerce",
        "industry": "retail",
        "departments": [DEPARTMENT_LAYER],
        "areas": ["order-support"],
        "dimensions": {"channel": ["chat"]},
        "region": "us",
    });
    sqlx::query(
        "UPDATE job_target SET selection = $2, updated_by = 'someone_else', \
                updated_at = updated_at + interval '1 second' \
          WHERE job_id = $1",
    )
    .bind(f.job.job_id)
    .bind(&changed)
    .execute(&e.owner)
    .await
    .unwrap();
    let rev_before: i64 = sqlx::query_scalar("SELECT draft_rev FROM jobs WHERE id = $1")
        .bind(f.job.job_id)
        .fetch_one(&e.owner)
        .await
        .unwrap();
    let tok = person("u-admin", &[]);
    let (s, b) = accept(&e, sp.id, &tok).await;
    assert_eq!(s, StatusCode::CONFLICT, "{b}");
    assert_eq!(b["error"]["code"], json!("selection_changed"), "{b}");
    let stored: Value = sqlx::query_scalar("SELECT selection FROM job_target WHERE job_id = $1")
        .bind(f.job.job_id)
        .fetch_one(&e.owner)
        .await
        .unwrap();
    assert_eq!(
        stored, changed,
        "the stale proposal did not overwrite the edit"
    );
    let rev_after: i64 = sqlx::query_scalar("SELECT draft_rev FROM jobs WHERE id = $1")
        .bind(f.job.job_id)
        .fetch_one(&e.owner)
        .await
        .unwrap();
    assert_eq!(rev_after, rev_before, "no draft write on a refused accept");
    let state: String = sqlx::query_scalar("SELECT state FROM authoring_proposal WHERE id = $1")
        .bind(sp.id)
        .fetch_one(&e.owner)
        .await
        .unwrap();
    assert_eq!(state, "open");
}

/// RM1 follow-up: a job_target row whose `updated_at` is NULL (present, never written) drafts a
/// selection baseline `{"present": true, "at": null}` instead of crashing; accept succeeds 200 and
/// saves the selection. Setting `updated_at` after a NULL-baseline draft is still refused 409
/// `selection_changed`.
#[tokio::test]
async fn selection_accept_with_null_updated_at_baseline_succeeds_and_guards_change() {
    let e = common::env().await;
    let f = design_contract::new_job(&e).await;
    insert_user(&e.owner, "u-admin", f.tenant, "tenant_admin").await;
    sqlx::query(
        "UPDATE tenants SET industry = 'retail', departments = $2, region = 'eu', languages = $3 WHERE id = $1",
    )
    .bind(f.tenant)
    .bind(vec![DEPARTMENT_LAYER.to_string()])
    .bind(vec!["en".to_string()])
    .execute(&e.owner)
    .await
    .unwrap();
    // the job_target CHECK pairs updated_by/updated_at, so NULL both
    sqlx::query("UPDATE job_target SET updated_at = NULL, updated_by = NULL WHERE job_id = $1")
        .bind(f.job.job_id)
        .execute(&e.owner)
        .await
        .unwrap();
    let session = insert_session_row(&e, f.tenant, "u-admin", "review", None).await;
    let model = session_model(&e, f.tenant, session).await;
    let t = tenant_ctx(f.tenant, "u-admin");
    let proposals = draft_proposal(
        &e.state.db,
        &e.state,
        &t,
        &model,
        "",
        &[],
        Some(("retail", "customer_service")),
        Some(f.job.job_key.as_str()),
    )
    .await
    .expect("proposals are drafted against a NULL updated_at baseline");
    let sp = proposals
        .iter()
        .find(|p| p.kind == "selection")
        .expect("selection proposal");
    assert_eq!(
        sp.payload["expected_updated_at"],
        json!({"present": true, "at": null}),
        "{}",
        sp.payload
    );
    let proposed = sp.payload["selection"].clone();
    let tok = person("u-admin", &[]);
    let (s, b) = accept(&e, sp.id, &tok).await;
    assert_eq!(s, StatusCode::OK, "{b}");
    assert_eq!(b["proposal"]["state"], json!("accepted"), "{b}");
    let stored: Value = sqlx::query_scalar("SELECT selection FROM job_target WHERE job_id = $1")
        .bind(f.job.job_id)
        .fetch_one(&e.owner)
        .await
        .unwrap();
    assert_eq!(
        stored, proposed,
        "the accepted selection is saved to the job_target"
    );

    // a fresh NULL-baseline draft is refused 409 selection_changed once updated_at is set
    sqlx::query("UPDATE job_target SET updated_at = NULL, updated_by = NULL WHERE job_id = $1")
        .bind(f.job.job_id)
        .execute(&e.owner)
        .await
        .unwrap();
    let session2 = insert_session_row(&e, f.tenant, "u-admin", "review", None).await;
    let model2 = session_model(&e, f.tenant, session2).await;
    let proposals2 = draft_proposal(
        &e.state.db,
        &e.state,
        &t,
        &model2,
        "",
        &[],
        Some(("retail", "customer_service")),
        Some(f.job.job_key.as_str()),
    )
    .await
    .expect("second draft against a NULL baseline");
    let sp2 = proposals2
        .iter()
        .find(|p| p.kind == "selection")
        .expect("second selection proposal");
    assert_eq!(
        sp2.payload["expected_updated_at"],
        json!({"present": true, "at": null}),
        "{}",
        sp2.payload
    );
    sqlx::query(
        "UPDATE job_target SET updated_at = now(), updated_by = 'someone_else' WHERE job_id = $1",
    )
    .bind(f.job.job_id)
    .execute(&e.owner)
    .await
    .unwrap();
    let (s, b) = accept(&e, sp2.id, &tok).await;
    assert_eq!(s, StatusCode::CONFLICT, "{b}");
    assert_eq!(b["error"]["code"], json!("selection_changed"), "{b}");
    let state: String = sqlx::query_scalar("SELECT state FROM authoring_proposal WHERE id = $1")
        .bind(sp2.id)
        .fetch_one(&e.owner)
        .await
        .unwrap();
    assert_eq!(state, "open");
}

/// M7/M9: an existing job adds a second department of the same industry: the selection keeps the
/// current department and adds the picked one, with the `selection.departments.added` suggestion and its
/// provenance; the journey_draft carries an empty department because the job does not select it yet.
#[tokio::test]
async fn existing_job_same_industry_add_department_proposal() {
    let e = common::env().await;
    let f = design_contract::new_job(&e).await;
    insert_user(&e.owner, "u-admin", f.tenant, "tenant_admin").await;
    add_retail_department(&e, "billing", "Billing").await;
    let session = insert_session_row(&e, f.tenant, "u-admin", "review", None).await;
    let model = session_model(&e, f.tenant, session).await;
    let t = tenant_ctx(f.tenant, "u-admin");
    let proposals = draft_proposal(
        &e.state.db,
        &e.state,
        &t,
        &model,
        "Add billing",
        &[],
        Some(("retail", "billing")),
        Some(f.job.job_key.as_str()),
    )
    .await
    .expect("proposals are drafted");
    assert_eq!(proposals[0].kind, "selection");
    let sel = &proposals[0].payload;
    assert_eq!(
        sel["selection"]["departments"],
        json!([DEPARTMENT_LAYER, "industry_dept/retail/billing"]),
        "{sel}"
    );
    assert_eq!(
        sel["current_selection"]["departments"],
        json!([DEPARTMENT_LAYER]),
        "{sel}"
    );
    let suggestions = sel["suggestions"].as_array().expect("suggestions");
    let added = suggestions
        .iter()
        .find(|s| s["field"] == json!("selection.departments.added"))
        .expect("selection.departments.added suggestion");
    assert_eq!(
        added["value"],
        json!("industry_dept/retail/billing"),
        "{added}"
    );
    assert_eq!(added["source"], json!(SOURCE_TENANT_EVIDENCE), "{added}");
    assert!(
        added["evidence"]
            .as_array()
            .unwrap()
            .iter()
            .any(|ev| ev["quote"] == json!("industry_dept/retail/billing")),
        "{added}"
    );
    let jp = proposals
        .iter()
        .find(|p| p.kind == "journey_draft")
        .expect("journey_draft");
    assert_eq!(
        jp.payload["department"],
        json!(""),
        "billing is not in the job's current selection yet: {}",
        jp.payload
    );
}

/// RH2: an existing job's knowledge kinds fold from its OWN pinned template version, never the newest
/// platform tags: a kind added by department v2 is not proposed for a job pinned to v1; a job pinned to
/// the newest template (which includes v2) gets the proposal once unbound.
#[tokio::test]
async fn existing_job_pins_its_own_template_version_for_knowledge_kinds() {
    let e = common::env().await;
    common::platform::offering(&e).await;
    let tenant_v1 = Uuid::now_v7();
    let f_v1 =
        design_contract::new_job_for_on(&e, tenant_v1, (common::platform::JOB_LAYER.to_owned(), 1))
            .await;
    let pins_v1: Value = sqlx::query_scalar("SELECT pins FROM jobs WHERE id = $1")
        .bind(f_v1.job.job_id)
        .fetch_one(&e.owner)
        .await
        .unwrap();
    assert!(
        pins_v1
            .as_array()
            .unwrap()
            .iter()
            .any(|p| p["layer"] == json!(DEPARTMENT_LAYER) && p["version"] == json!(1)),
        "the v1 job pins the department at v1: {pins_v1}"
    );

    // department v2 adds a required knowledge kind with a pack pin
    add_row(
        &e,
        DEPARTMENT_LAYER,
        "stage_knowledge_kind",
        "support|policy.returns",
        json!({"label": "Returns policy", "required": true}),
    )
    .await;
    add_row(
        &e,
        DEPARTMENT_LAYER,
        "knowledge_pack",
        "support|policy.returns|care_pack",
        json!({"version": 1}),
    )
    .await;
    tag(&e, DEPARTMENT_LAYER).await;

    let session_v1 = insert_session_row(&e, tenant_v1, "u-admin", "review", None).await;
    let model_v1 = session_model(&e, tenant_v1, session_v1).await;
    let t_v1 = tenant_ctx(tenant_v1, "u-admin");
    let proposals_v1 = draft_proposal(
        &e.state.db,
        &e.state,
        &t_v1,
        &model_v1,
        "",
        &[],
        Some(("retail", "customer_service")),
        Some(f_v1.job.job_key.as_str()),
    )
    .await
    .expect("v1 job proposals are drafted");
    assert_eq!(proposals_v1[0].kind, "selection");
    assert!(
        proposals_v1.iter().all(|p| p.kind != "knowledge_kind"),
        "a kind added by department v2 is not proposed for a job pinned to v1: {:?}",
        proposals_v1
            .iter()
            .map(|p| (&p.kind, &p.target_kind))
            .collect::<Vec<_>>()
    );

    // a job pinned to the newest template (department v2) does get the proposal once unbound
    add_row(
        &e,
        common::platform::JOB_LAYER,
        "job_setting",
        "rh2_bump",
        json!({"label": "Bump"}),
    )
    .await;
    tag(&e, common::platform::JOB_LAYER).await;
    let tenant_v2 = Uuid::now_v7();
    let template = design_contract::latest_template(&e).await;
    let f_v2 = design_contract::new_job_for_on(&e, tenant_v2, template).await;
    clear_kind_binding(&e, f_v2.job.job_id, "support", "policy.returns").await;
    let session_v2 = insert_session_row(&e, tenant_v2, "u-admin", "review", None).await;
    let model_v2 = session_model(&e, tenant_v2, session_v2).await;
    let t_v2 = tenant_ctx(tenant_v2, "u-admin");
    let proposals_v2 = draft_proposal(
        &e.state.db,
        &e.state,
        &t_v2,
        &model_v2,
        "",
        &[],
        Some(("retail", "customer_service")),
        Some(f_v2.job.job_key.as_str()),
    )
    .await
    .expect("v2 job proposals are drafted");
    let kp = proposals_v2
        .iter()
        .find(|p| p.kind == "knowledge_kind")
        .expect("a v2-pinned job gets the knowledge kind proposal");
    assert_eq!(kp.target_kind, "support|policy.returns");
    assert_eq!(kp.payload["packs"], json!(["care_pack@1"]));
}

/// H3: an archived job is 422 `unknown_job` as a draft target and 404 `job_not_found` on selection and
/// knowledge_kind accept.
#[tokio::test]
async fn archived_job_is_refused_by_draft_and_accept() {
    let e = common::env().await;
    let f = design_contract::new_job(&e).await;
    insert_user(&e.owner, "u-admin", f.tenant, "tenant_admin").await;
    insert_user(&e.owner, "u-jd", f.tenant, "job_designer").await;
    sqlx::query(
        "UPDATE tenants SET industry = 'retail', departments = $2, region = NULL, languages = $3 WHERE id = $1",
    )
    .bind(f.tenant)
    .bind(vec![DEPARTMENT_LAYER.to_string()])
    .bind(vec!["en".to_string()])
    .execute(&e.owner)
    .await
    .unwrap();
    let session = insert_session_row(&e, f.tenant, "u-admin", "review", None).await;
    let model = session_model(&e, f.tenant, session).await;
    let t = tenant_ctx(f.tenant, "u-admin");
    sqlx::query("UPDATE jobs SET status = 'archived', archived_at = now() WHERE id = $1")
        .bind(f.job.job_id)
        .execute(&e.owner)
        .await
        .unwrap();
    let err = draft_proposal(
        &e.state.db,
        &e.state,
        &t,
        &model,
        "",
        &[],
        Some(("retail", "customer_service")),
        Some(f.job.job_key.as_str()),
    )
    .await
    .expect_err("archived job refused");
    assert_eq!(err.code(), "unknown_job");
    assert_eq!(err.status_and_code().0, StatusCode::UNPROCESSABLE_ENTITY);

    let selection = insert_proposal_row(
        &e,
        f.tenant,
        session,
        Some(f.job.job_id),
        "selection",
        "release",
        "J14",
        "selection",
        &json!({"selection": {"industry": "retail", "departments": [DEPARTMENT_LAYER]}}),
    )
    .await;
    let admin = person("u-admin", &[]);
    let (s, b) = accept(&e, selection, &admin).await;
    assert_eq!(s, StatusCode::NOT_FOUND, "{b}");
    assert_eq!(b["error"]["code"], json!("job_not_found"), "{b}");

    let knowledge = insert_proposal_row(
        &e,
        f.tenant,
        session,
        Some(f.job.job_id),
        "knowledge_kind",
        "knowledge",
        "J10",
        "support|policy.returns",
        &json!({"stage": "support", "kind": "policy.returns", "store": "support"}),
    )
    .await;
    let jd = person("u-jd", &[]);
    let (s, b) = accept(&e, knowledge, &jd).await;
    assert_eq!(s, StatusCode::NOT_FOUND, "{b}");
    assert_eq!(b["error"]["code"], json!("job_not_found"), "{b}");
}

/// H6: unknown proposal id 404; NULL job_id 422 `proposal_missing_job`; malformed knowledge_kind
/// payloads 422 `proposal_not_acceptable` and leave the proposal open.
#[tokio::test]
async fn knowledge_accept_malformed_payloads_and_missing_job() {
    let e = common::env().await;
    let f = design_contract::new_job(&e).await;
    insert_user(&e.owner, "u-admin", f.tenant, "tenant_admin").await;
    insert_user(&e.owner, "u-jd", f.tenant, "job_designer").await;
    let admin = person("u-admin", &[]);
    let jd = person("u-jd", &[]);
    let session = insert_session_row(&e, f.tenant, "u-jd", "review", None).await;

    let (s, b) = accept(&e, Uuid::new_v4(), &admin).await;
    assert_eq!(s, StatusCode::NOT_FOUND, "{b}");
    assert_eq!(
        b["error"]["code"],
        json!("authoring_proposal_not_found"),
        "{b}"
    );

    let selection = insert_proposal_row(
        &e,
        f.tenant,
        session,
        None,
        "selection",
        "release",
        "J14",
        "selection",
        &json!({"selection": {"industry": "retail", "departments": [DEPARTMENT_LAYER]}}),
    )
    .await;
    let (s, b) = accept(&e, selection, &admin).await;
    assert_eq!(s, StatusCode::UNPROCESSABLE_ENTITY, "{b}");
    assert_eq!(b["error"]["code"], json!("proposal_missing_job"), "{b}");
    let knowledge = insert_proposal_row(
        &e,
        f.tenant,
        session,
        None,
        "knowledge_kind",
        "knowledge",
        "J10",
        "support|policy.returns",
        &json!({"stage": "support", "kind": "policy.returns", "store": "support"}),
    )
    .await;
    let (s, b) = accept(&e, knowledge, &jd).await;
    assert_eq!(s, StatusCode::UNPROCESSABLE_ENTITY, "{b}");
    assert_eq!(b["error"]["code"], json!("proposal_missing_job"), "{b}");

    for payload in [
        json!({"kind": "policy.returns", "store": "support"}),
        json!({"stage": "support", "store": "support"}),
        json!({"stage": "support", "kind": "policy.returns", "packs": "care_pack@1"}),
        json!({"stage": "support", "kind": "policy.returns", "store": 42}),
        json!({"stage": "support", "kind": "policy.returns"}),
        json!({"stage": "support", "kind": "policy.returns", "packs": []}),
        json!({"stage": "support", "kind": "policy.returns", "packs": [123]}),
    ] {
        let id = insert_proposal_row(
            &e,
            f.tenant,
            session,
            Some(f.job.job_id),
            "knowledge_kind",
            "knowledge",
            "J10",
            "support|policy.returns",
            &payload,
        )
        .await;
        let (s, b) = accept(&e, id, &jd).await;
        assert_eq!(
            s,
            StatusCode::UNPROCESSABLE_ENTITY,
            "payload {payload}: {b}"
        );
        assert_eq!(
            b["error"]["code"],
            json!("proposal_not_acceptable"),
            "payload {payload}: {b}"
        );
        let state: String =
            sqlx::query_scalar("SELECT state FROM authoring_proposal WHERE id = $1")
                .bind(id)
                .fetch_one(&e.owner)
                .await
                .unwrap();
        assert_eq!(state, "open", "payload {payload}");
    }
}

/// RL8: the platform-pack suggestions of a selection proposal are ranked by (key, version) and capped
/// at 50, like `read_knowledge`.
#[tokio::test]
async fn selection_pack_suggestions_are_capped_at_fifty() {
    let e = common::env().await;
    let tenant = Uuid::now_v7();
    insert_tenant(&e.owner, tenant, &format!("S4 packs {tenant}")).await;
    sqlx::query(
        "UPDATE tenants SET industry = 'retail', departments = $2, region = NULL, languages = $3 WHERE id = $1",
    )
    .bind(tenant)
    .bind(vec![DEPARTMENT_LAYER.to_string()])
    .bind(vec!["en".to_string()])
    .execute(&e.owner)
    .await
    .unwrap();
    for n in 0..55 {
        let key = format!("pack_{n:02}");
        sqlx::query(
            "INSERT INTO platform_pack \
                (tenant_id, pack_key, version, root_id, published_at, listed, state) \
             VALUES ($1, $2, 1, $3, now(), true, 'published')",
        )
        .bind(tenant)
        .bind(&key)
        .bind(Uuid::new_v4())
        .execute(&e.owner)
        .await
        .unwrap();
    }
    let session = insert_session_row(&e, tenant, "u-admin", "create", None).await;
    let model = session_model(&e, tenant, session).await;
    let t = tenant_ctx(tenant, "u-admin");
    let proposals = draft_proposal(
        &e.state.db,
        &e.state,
        &t,
        &model,
        "",
        &[],
        Some(("retail", "customer_service")),
        None,
    )
    .await
    .expect("a proposal is drafted");
    let suggestions = proposals[0].payload["suggestions"]
        .as_array()
        .expect("suggestions");
    let packs: Vec<&str> = suggestions
        .iter()
        .filter_map(|s| s["field"].as_str())
        .filter(|f| f.starts_with("platform_pack."))
        .collect();
    assert_eq!(packs.len(), 50, "pack suggestions are capped at fifty");
    assert_eq!(packs.first(), Some(&"platform_pack.pack_00@1"));
    assert_eq!(packs.last(), Some(&"platform_pack.pack_49@1"));
}

/// L3: a classifier 503 from a bound provider propagates instead of silently falling back to the
/// tenant profile; nothing is drafted.
async fn unavailable_completions() -> (StatusCode, Json<Value>) {
    (
        StatusCode::SERVICE_UNAVAILABLE,
        Json(json!({"error": "down"})),
    )
}

#[tokio::test]
async fn classifier_unavailable_propagates_instead_of_profile_fallback() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let app = Router::new().route("/v1/chat/completions", post(unavailable_completions));
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let tenant = Uuid::now_v7();
    let e = common::env_with(|vars| configure_provider_env(vars, tenant, addr.port())).await;
    insert_tenant(&e.owner, tenant, &format!("S4 l3 {tenant}")).await;
    insert_user(&e.owner, "u-im", tenant, "integrations_manager").await;
    sqlx::query(
        "UPDATE tenants SET industry = 'retail', departments = $2, region = NULL, languages = $3 WHERE id = $1",
    )
    .bind(tenant)
    .bind(vec![DEPARTMENT_LAYER.to_string()])
    .bind(vec!["en".to_string()])
    .execute(&e.owner)
    .await
    .unwrap();
    bind_generator_provider(&e, "u-im", &format!("http://{addr}/v1")).await;
    let session = insert_session_row(&e, tenant, "u-im", "create", None).await;
    let model = session_model(&e, tenant, session).await;
    let t = tenant_ctx(tenant, "u-im");
    let err = draft_proposal(
        &e.state.db,
        &e.state,
        &t,
        &model,
        "We run a retail customer service desk",
        &[],
        None,
        None,
    )
    .await
    .expect_err("the classifier's 503 propagates instead of profile fallback");
    assert_eq!(err.code(), "unavailable");
    assert_eq!(err.status_and_code().0, StatusCode::SERVICE_UNAVAILABLE);
    let count: i64 =
        sqlx::query_scalar("SELECT count(*) FROM authoring_proposal WHERE tenant_id = $1")
            .bind(tenant)
            .fetch_one(&e.owner)
            .await
            .unwrap();
    assert_eq!(count, 0, "nothing was drafted");
}

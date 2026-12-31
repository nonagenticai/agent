//! Slice S5 tests: ja-portfolio.1, ja-portfolio.2.
use crate::common;

use axum::body::Body;
use axum::http::{Request, StatusCode};
use common::platform;
use common::{insert_tenant, insert_user, json, licence_active, person, send, super_admin};
use serde_json::{Value, json};
use uuid::Uuid;

fn in_tenant(mut r: Request<Body>, t: Uuid) -> Request<Body> {
    r.headers_mut()
        .insert("x-active-tenant-id", t.to_string().parse().unwrap());
    r
}

/// A tenant with a tenant_admin `u-admin`.
async fn tenant(e: &common::TestEnv) -> Uuid {
    let t = Uuid::new_v4();
    insert_tenant(&e.owner, t, &format!("Portfolio {t}")).await;
    insert_user(&e.owner, "u-admin", t, "tenant_admin").await;
    licence_active(&e.owner, t).await;
    t
}

/// A job of `t` created from the platform offering's template (`POST /api/jobs`, creation hook ran).
async fn create_job(e: &common::TestEnv, t: Uuid, key: &str, label: &str) -> Uuid {
    let template = format!("{}@v{}", platform::JOB_LAYER, platform::VERSION);
    let (s, b) = send(
        &e.app,
        in_tenant(
            json(
                "POST",
                "/api/jobs",
                Some(&super_admin()),
                json!({"template": template, "key": key, "label": label}),
            ),
            t,
        ),
    )
    .await;
    assert_eq!(s, StatusCode::CREATED, "{b}");
    sqlx::query_scalar("SELECT id FROM jobs WHERE tenant_id = $1 AND key = $2")
        .bind(t)
        .bind(key)
        .fetch_one(&e.owner)
        .await
        .unwrap()
}

/// The activities and objects both jobs share (written as tenant `activity` overlay extensions).
const SHARED_ACTIVITIES: [(&str, &str, &str); 4] = [
    ("support:order_status", "Order status", "order"),
    ("support:return_item", "Return item", "case"),
    ("support:refund", "Refund", "case"),
    ("support:track_delivery", "Track delivery", "delivery"),
];

/// One tenant `activity` overlay extension row (owner pool, not the design track).
async fn add_activity_overlay(
    e: &common::TestEnv,
    t: Uuid,
    job: Uuid,
    key: &str,
    stage: &str,
    label: &str,
    object: &str,
) {
    let item = json!({
        "key": key,
        "stage": stage,
        "actor": "customer",
        "label": label,
        "trigger": "",
        "also_in_stages": [],
        "objects": [{
            "object": object,
            "role": "subject",
            "fields": [],
            "required_inputs": []
        }],
        "operations": []
    });
    sqlx::query(
        "INSERT INTO job_overlay_row (tenant_id, job_id, object, key, kind, item, updated_by) \
         VALUES ($1, $2, 'activity', $3, 'extension', $4, 'test')",
    )
    .bind(t)
    .bind(job)
    .bind(key)
    .bind(&item)
    .execute(&e.owner)
    .await
    .unwrap();
}

/// Give `job` the shared activity extension rows and objects (owner pool, not the design track: the test seeds
/// the portfolio it analyses).
async fn add_activity_overlays(e: &common::TestEnv, t: Uuid, job: Uuid) {
    for (key, label, object) in SHARED_ACTIVITIES {
        add_activity_overlay(e, t, job, key, "support", label, object).await;
    }
}

/// Run the portfolio analysis as the tenant_admin and return the response body.
async fn analyse(e: &common::TestEnv, t: Uuid) -> Value {
    let admin = person("u-admin", &[]);
    let (s, body) = send(
        &e.app,
        in_tenant(
            json(
                "POST",
                "/api/authoring/portfolio/analyse",
                Some(&admin),
                json!({}),
            ),
            t,
        ),
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{body}");
    body
}

/// Replace a job's draft selection with the given departments of the platform industry.
async fn set_selection(e: &common::TestEnv, t: Uuid, job: Uuid, departments: &[&str]) {
    let selection = json!({
        "profile": platform::PROFILE,
        "industry": platform::INDUSTRY,
        "departments": departments,
    });
    let n =
        sqlx::query("UPDATE job_target SET selection = $3 WHERE tenant_id = $1 AND job_id = $2")
            .bind(t)
            .bind(job)
            .bind(&selection)
            .execute(&e.owner)
            .await
            .unwrap()
            .rows_affected();
    assert_eq!(n, 1, "job_target row exists for {job}");
}

/// One `job_knowledge_kind` row (owner pool).
#[allow(clippy::too_many_arguments)]
async fn add_kind(
    e: &common::TestEnv,
    t: Uuid,
    job: Uuid,
    stage: &str,
    kind: &str,
    required: bool,
    tenant_data: bool,
    store_path: Option<&str>,
    packs: &[&str],
) {
    let packs: Vec<String> = packs.iter().map(|p| (*p).to_owned()).collect();
    sqlx::query(
        "INSERT INTO job_knowledge_kind \
            (tenant_id, job_id, stage, kind, required, tenant_data, description, origin, store_path, packs, \
             packs_source, updated_by) \
         VALUES ($1, $2, $3, $4, $5, $6, 'test kind', 'tenant', $7, $8, 'binding', 'test') \
         ON CONFLICT (tenant_id, job_id, stage, kind) DO UPDATE \
            SET required = EXCLUDED.required, tenant_data = EXCLUDED.tenant_data, \
                store_path = EXCLUDED.store_path, packs = EXCLUDED.packs",
    )
    .bind(t)
    .bind(job)
    .bind(stage)
    .bind(kind)
    .bind(required)
    .bind(tenant_data)
    .bind(store_path)
    .bind(packs)
    .execute(&e.owner)
    .await
    .unwrap();
}

/// One `knowledge_store` row (owner pool); `kind` is `group` or `leaf`.
async fn add_store(
    e: &common::TestEnv,
    t: Uuid,
    key: &str,
    kind: &str,
    parent: Option<Uuid>,
) -> Uuid {
    let id = Uuid::new_v4();
    sqlx::query(
        "INSERT INTO knowledge_store (tenant_id, id, key, label, parent_id, kind, region, updated_by) \
         VALUES ($1, $2, $3, $3, $4, $5, 'eu', 'test')",
    )
    .bind(t)
    .bind(id)
    .bind(key)
    .bind(parent)
    .bind(kind)
    .execute(&e.owner)
    .await
    .unwrap();
    id
}

/// One `platform_pack` cache row (owner pool).
#[allow(clippy::too_many_arguments)]
async fn add_pack(
    e: &common::TestEnv,
    t: Uuid,
    key: &str,
    version: i32,
    listed: bool,
    unreadable: bool,
    state: Option<&str>,
    excluded_by: Option<&str>,
) {
    sqlx::query(
        "INSERT INTO platform_pack \
            (tenant_id, pack_key, version, root_id, listed, unreadable_at, state, excluded_by) \
         VALUES ($1, $2, $3, $4, $5, CASE WHEN $6 THEN now() ELSE NULL END, $7, $8)",
    )
    .bind(t)
    .bind(key)
    .bind(version)
    .bind(Uuid::new_v4())
    .bind(listed)
    .bind(unreadable)
    .bind(state)
    .bind(excluded_by)
    .execute(&e.owner)
    .await
    .unwrap();
}

/// One cached leaf of pack `key@version` (`platform_pack_leaf`, PK-7).
async fn add_pack_leaf(e: &common::TestEnv, t: Uuid, key: &str, version: i32) {
    sqlx::query(
        "INSERT INTO platform_pack_leaf (tenant_id, pack_key, version, leaf_id, path) \
         VALUES ($1, $2, $3, $4, ARRAY['root', 'leaf'])",
    )
    .bind(t)
    .bind(key)
    .bind(version)
    .bind(Uuid::new_v4())
    .execute(&e.owner)
    .await
    .unwrap();
}

/// A direct upload into `store` in `language` with one readable (error-free) file, so
/// `coverage::leaf_languages` counts the leaf as fed.
async fn add_upload(e: &common::TestEnv, t: Uuid, store: Uuid, language: &str) {
    sqlx::query(
        "INSERT INTO knowledge_upload (tenant_id, id, store_id, language, files, created_by) \
         VALUES ($1, $2, $3, $4, $5, 'test')",
    )
    .bind(t)
    .bind(Uuid::new_v4())
    .bind(store)
    .bind(language)
    .bind(json!([{
        "name": "doc.md",
        "bytes": 1,
        "content_type": "text/markdown",
        "ingest_job_id": null,
        "error": null
    }]))
    .execute(&e.owner)
    .await
    .unwrap();
}

/// `count` runtime cases for `job`, numbered from `start`.
async fn add_cases(e: &common::TestEnv, t: Uuid, job: Uuid, start: usize, count: usize) {
    for i in 0..count {
        let n = start + i + 1;
        sqlx::query(
            "INSERT INTO agent_case (tenant_id, job_id, case_id, conversation_id, channel, env, draft_rev) \
             VALUES ($1, $2, $3, $4, 'web_chat', 'test', 0)",
        )
        .bind(t)
        .bind(job)
        .bind(format!("CS-{n}"))
        .bind(format!("conv-{n}"))
        .execute(&e.owner)
        .await
        .unwrap();
    }
}

/// Rows of the three job tables the analysis must never change.
async fn snapshot(e: &common::TestEnv, t: Uuid) -> (Vec<Value>, Vec<Value>, Vec<Value>) {
    let jobs: Vec<Value> =
        sqlx::query_scalar("SELECT to_jsonb(j) FROM jobs j WHERE j.tenant_id = $1 ORDER BY j.id")
            .bind(t)
            .fetch_all(&e.owner)
            .await
            .unwrap();
    let targets: Vec<Value> = sqlx::query_scalar(
        "SELECT to_jsonb(x) FROM job_target x WHERE x.tenant_id = $1 ORDER BY x.job_id",
    )
    .bind(t)
    .fetch_all(&e.owner)
    .await
    .unwrap();
    let kinds: Vec<Value> = sqlx::query_scalar(
        "SELECT to_jsonb(k) FROM job_knowledge_kind k WHERE k.tenant_id = $1 \
          ORDER BY k.job_id, k.stage, k.kind",
    )
    .bind(t)
    .fetch_all(&e.owner)
    .await
    .unwrap();
    (jobs, targets, kinds)
}

/// @verify=ja-portfolio.1: overlapping jobs are recommended for combining with evidence
#[tokio::test]
async fn ja_portfolio_1_overlapping_jobs_combine_recommendation() {
    let e = common::env().await;
    let t = tenant(&e).await;
    let job_a = create_job(&e, t, "job_a", "Job A").await;
    let job_b = create_job(&e, t, "job_b", "Job B").await;
    add_activity_overlays(&e, t, job_a).await;
    add_activity_overlays(&e, t, job_b).await;

    let before = snapshot(&e, t).await;
    let admin = person("u-admin", &[]);
    let (s, body) = send(
        &e.app,
        json(
            "POST",
            "/api/authoring/portfolio/analyse",
            Some(&admin),
            json!({}),
        ),
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{body}");

    let recs = body["recommendations"]
        .as_array()
        .expect("recommendations array");
    let combines: Vec<&Value> = recs.iter().filter(|r| r["kind"] == "combine").collect();
    assert_eq!(combines.len(), 1, "{body}");
    let rec = combines[0];
    let ids: Vec<String> = rec["job_ids"]
        .as_array()
        .expect("job_ids array")
        .iter()
        .filter_map(Value::as_str)
        .map(str::to_owned)
        .collect();
    assert_eq!(ids.len(), 2, "{rec}");
    assert!(
        ids.contains(&job_a.to_string()) && ids.contains(&job_b.to_string()),
        "combine names both jobs: {rec}"
    );
    let mut canonical = [job_a, job_b];
    canonical.sort();
    let expected_ids: Vec<String> = canonical.iter().map(|id| id.to_string()).collect();
    assert_eq!(
        ids, expected_ids,
        "job_ids are canonical UUID ascending: {rec}"
    );
    let jobs_ev = rec["evidence"]["jobs"]
        .as_array()
        .expect("evidence.jobs array");
    assert_eq!(jobs_ev.len(), 2, "{rec}");
    for (i, id) in canonical.iter().enumerate() {
        let (key, label) = if *id == job_a {
            ("job_a", "Job A")
        } else {
            ("job_b", "Job B")
        };
        assert_eq!(
            jobs_ev[i]["id"].as_str(),
            Some(expected_ids[i].as_str()),
            "{rec}"
        );
        assert_eq!(jobs_ev[i]["key"].as_str(), Some(key), "{rec}");
        assert_eq!(jobs_ev[i]["label"].as_str(), Some(label), "{rec}");
    }
    let shared = rec["evidence"]["shared_activities"]
        .as_array()
        .expect("evidence.shared_activities array");
    assert!(!shared.is_empty(), "{rec}");
    for (key, _, _) in SHARED_ACTIVITIES {
        assert!(
            shared.iter().filter_map(Value::as_str).any(|s| s == key),
            "expected shared activity {key} in {shared:?}"
        );
    }

    let after = snapshot(&e, t).await;
    assert_eq!(
        before, after,
        "analyse changed jobs, job_target or job_knowledge_kind"
    );
}

/// @verify=ja-portfolio.2: the analysis is read-only across every job of the tenant
#[tokio::test]
async fn ja_portfolio_2_analysis_is_read_only() {
    let e = common::env().await;
    let t = tenant(&e).await;
    let job_a = create_job(&e, t, "job_a", "Job A").await;
    let job_b = create_job(&e, t, "job_b", "Job B").await;
    add_activity_overlays(&e, t, job_a).await;
    add_activity_overlays(&e, t, job_b).await;

    let before = snapshot(&e, t).await;
    let trails_before = audit_and_ledger_snapshot(&e, t).await;
    let admin = person("u-admin", &[]);
    for _ in 0..2 {
        let (s, body) = send(
            &e.app,
            json(
                "POST",
                "/api/authoring/portfolio/analyse",
                Some(&admin),
                json!({}),
            ),
        )
        .await;
        assert_eq!(s, StatusCode::OK, "{body}");
        assert!(body["recommendations"].is_array(), "{body}");
    }
    let after = snapshot(&e, t).await;
    assert_eq!(
        before, after,
        "portfolio analysis must not change jobs, job_target or job_knowledge_kind"
    );
    let trails_after = audit_and_ledger_snapshot(&e, t).await;
    assert_eq!(
        trails_before, trails_after,
        "portfolio analysis must not write audit_event or draft_ledger"
    );
    let written: i64 =
        sqlx::query_scalar("SELECT count(*) FROM authoring_recommendation WHERE tenant_id = $1")
            .bind(t)
            .fetch_one(&e.owner)
            .await
            .unwrap();
    assert!(written > 0, "analysis wrote its recommendations");
}

/// A recommendation the next analysis no longer produces is closed (`dismissed`), not returned
/// forever: after the shared activities are removed the combine advice disappears.
#[tokio::test]
async fn stale_recommendations_are_closed_by_the_next_analysis() {
    let e = common::env().await;
    let t = tenant(&e).await;
    let job_a = create_job(&e, t, "job_a", "Job A").await;
    let job_b = create_job(&e, t, "job_b", "Job B").await;
    add_activity_overlays(&e, t, job_a).await;
    add_activity_overlays(&e, t, job_b).await;
    let admin = person("u-admin", &[]);
    let analyse = || async {
        let (s, body) = send(
            &e.app,
            json(
                "POST",
                "/api/authoring/portfolio/analyse",
                Some(&admin),
                json!({}),
            ),
        )
        .await;
        assert_eq!(s, StatusCode::OK, "{body}");
        body
    };

    let first = analyse().await;
    let combines = |b: &Value| -> usize {
        b["recommendations"]
            .as_array()
            .expect("recommendations array")
            .iter()
            .filter(|r| r["kind"] == "combine")
            .count()
    };
    assert_eq!(combines(&first), 1, "{first}");

    // the two jobs no longer share activities
    sqlx::query("DELETE FROM job_overlay_row WHERE tenant_id = $1 AND job_id = $2")
        .bind(t)
        .bind(job_b)
        .execute(&e.owner)
        .await
        .unwrap();

    let second = analyse().await;
    assert_eq!(
        combines(&second),
        0,
        "stale combine advice is not returned: {second}"
    );
    let open: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM authoring_recommendation \
          WHERE tenant_id = $1 AND kind = 'combine' AND status = 'open'",
    )
    .bind(t)
    .fetch_one(&e.owner)
    .await
    .unwrap();
    assert_eq!(open, 0, "the stale row was closed");
}

/// A job selecting two departments with activities in at least two distinct `stage:` groups yields a split
/// recommendation; one department never does.
#[tokio::test]
async fn split_recommendation_for_two_departments_and_two_stage_groups() {
    let e = common::env().await;
    let t = tenant(&e).await;
    let job = create_job(&e, t, "job_split", "Job Split").await;
    add_activity_overlay(
        &e,
        t,
        job,
        "support:order_status",
        "support",
        "Order status",
        "order",
    )
    .await;
    add_activity_overlay(
        &e,
        t,
        job,
        "billing:take_payment",
        "billing",
        "Take payment",
        "case",
    )
    .await;

    // Default selection: one department, even with two stage groups: no split.
    let one_dept = analyse(&e, t).await;
    assert!(
        !one_dept["recommendations"]
            .as_array()
            .expect("recommendations array")
            .iter()
            .any(|r| r["kind"] == "split"),
        "one department never splits: {one_dept}"
    );

    set_selection(
        &e,
        t,
        job,
        &[platform::DEPARTMENT_LAYER, "industry_dept/retail/billing"],
    )
    .await;
    let two_depts = analyse(&e, t).await;
    let splits: Vec<&Value> = two_depts["recommendations"]
        .as_array()
        .expect("recommendations array")
        .iter()
        .filter(|r| r["kind"] == "split" && r["job_ids"] == json!([job.to_string()]))
        .collect();
    assert_eq!(splits.len(), 1, "{two_depts}");
    let rec = splits[0];
    let stages: Vec<&str> = rec["evidence"]["stages"]
        .as_array()
        .expect("evidence.stages array")
        .iter()
        .filter_map(Value::as_str)
        .collect();
    assert_eq!(stages, vec!["billing", "support"], "{rec}");
    assert_eq!(
        rec["evidence"]["jobs"],
        json!([{"id": job.to_string(), "key": "job_split", "label": "Job Split"}]),
        "{rec}"
    );
}

/// `unbound_knowledge` mirrors knowledge readiness: a required kind resolves through an existing tenant leaf
/// store (fed with a readable upload for `tenant_data`), or (unless `tenant_data`) a pinned pack with live
/// leaves; a `*|<kind>` row resolves it by the same rule. Stale store paths, unfed `tenant_data` leaves and
/// unpublishable/unreadable/leaf-less packs are flagged.
#[tokio::test]
async fn unbound_knowledge_mirrors_readiness() {
    let e = common::env().await;
    let t = tenant(&e).await;

    // The tenant's store tree: a fed leaf `faq` (one readable upload) and an unfed leaf.
    let faq = add_store(&e, t, "faq", "leaf", None).await;
    add_upload(&e, t, faq, "en").await;
    let _unfed = add_store(&e, t, "faq_unfed", "leaf", None).await;
    // The pack cache: `care_pack` is live (published, readable, with a cached leaf);
    // `draft_pack` is unpublishable; `bad_pack` is unreadable; `empty_pack` is published but has
    // no leaves.
    add_pack(&e, t, "care_pack", 1, true, false, Some("published"), None).await;
    add_pack_leaf(&e, t, "care_pack", 1).await;
    add_pack(&e, t, "draft_pack", 1, true, false, Some("draft"), None).await;
    add_pack(&e, t, "bad_pack", 1, true, true, Some("published"), None).await;
    add_pack(&e, t, "empty_pack", 1, true, false, Some("published"), None).await;

    // Job A: every required kind's binding fails to resolve.
    let job_a = create_job(&e, t, "job_unbound", "Job Unbound").await;
    add_kind(
        &e,
        t,
        job_a,
        "support",
        "policy.returns",
        true,
        false,
        None,
        &[],
    )
    .await;
    add_kind(
        &e,
        t,
        job_a,
        "support",
        "policy.stale",
        true,
        false,
        Some("faq/gone"),
        &[],
    )
    .await;
    add_kind(
        &e,
        t,
        job_a,
        "support",
        "policy.draft",
        true,
        false,
        None,
        &["draft_pack@1"],
    )
    .await;
    add_kind(
        &e,
        t,
        job_a,
        "support",
        "policy.unreadable",
        true,
        false,
        None,
        &["bad_pack@1"],
    )
    .await;
    add_kind(
        &e,
        t,
        job_a,
        "support",
        "policy.empty_pack",
        true,
        false,
        None,
        &["empty_pack@1"],
    )
    .await;
    add_kind(
        &e,
        t,
        job_a,
        "support",
        "tenant_pack_only",
        true,
        true,
        None,
        &["care_pack@1"],
    )
    .await;
    add_kind(
        &e,
        t,
        job_a,
        "support",
        "tenant_unfed",
        true,
        true,
        Some("faq_unfed"),
        &[],
    )
    .await;
    add_kind(
        &e,
        t,
        job_a,
        "support",
        "optional.unbound",
        false,
        false,
        None,
        &[],
    )
    .await;

    // Job B: every required kind resolves (own leaf, live pack, tenant leaf, wildcard leaf).
    let job_b = create_job(&e, t, "job_bound", "Job Bound").await;
    add_kind(
        &e,
        t,
        job_b,
        "support",
        "store_bound",
        true,
        false,
        Some("faq"),
        &[],
    )
    .await;
    add_kind(
        &e,
        t,
        job_b,
        "support",
        "store_unfed_allowed",
        true,
        false,
        Some("faq_unfed"),
        &[],
    )
    .await;
    add_kind(
        &e,
        t,
        job_b,
        "support",
        "pack_bound",
        true,
        false,
        None,
        &["care_pack@1"],
    )
    .await;
    add_kind(
        &e,
        t,
        job_b,
        "support",
        "tenant_store",
        true,
        true,
        Some("faq"),
        &[],
    )
    .await;
    add_kind(
        &e,
        t,
        job_b,
        "support",
        "wildcard_bound",
        true,
        false,
        None,
        &[],
    )
    .await;
    add_kind(
        &e,
        t,
        job_b,
        "*",
        "wildcard_bound",
        false,
        false,
        Some("faq"),
        &[],
    )
    .await;

    let body = analyse(&e, t).await;
    let recs = body["recommendations"]
        .as_array()
        .expect("recommendations array");
    let for_a: Vec<&Value> = recs
        .iter()
        .filter(|r| r["kind"] == "unbound_knowledge" && r["job_ids"] == json!([job_a.to_string()]))
        .collect();
    let for_b: Vec<&Value> = recs
        .iter()
        .filter(|r| r["kind"] == "unbound_knowledge" && r["job_ids"] == json!([job_b.to_string()]))
        .collect();
    assert_eq!(for_a.len(), 1, "{body}");
    assert!(
        for_b.is_empty(),
        "every bound kind of job_b resolves: {body}"
    );
    let rec = for_a[0];
    let mut missing: Vec<(String, String)> = rec["evidence"]["missing"]
        .as_array()
        .expect("evidence.missing array")
        .iter()
        .map(|m| {
            (
                m["stage"].as_str().unwrap_or_default().to_owned(),
                m["kind"].as_str().unwrap_or_default().to_owned(),
            )
        })
        .collect();
    missing.sort();
    let mut expected: Vec<(String, String)> = [
        ("support", "policy.returns"),
        ("support", "policy.stale"),
        ("support", "policy.draft"),
        ("support", "policy.unreadable"),
        ("support", "policy.empty_pack"),
        ("support", "tenant_pack_only"),
        ("support", "tenant_unfed"),
    ]
    .into_iter()
    .map(|(s, k)| (s.to_owned(), k.to_owned()))
    .collect();
    expected.sort();
    assert_eq!(missing, expected, "{rec}");
    assert_eq!(
        rec["evidence"]["jobs"],
        json!([{"id": job_a.to_string(), "key": "job_unbound", "label": "Job Unbound"}]),
        "{rec}"
    );
}

/// Two similar jobs where one has at most 1/3 the other's case volume produce `low_volume_duplicate` with
/// low/high evidence ordered by volume, while the stored `job_ids` key stays canonical across volume swaps.
#[tokio::test]
async fn low_volume_duplicate_and_canonical_key_stability() {
    let e = common::env().await;
    let t = tenant(&e).await;
    let job_a = create_job(&e, t, "job_a", "Job A").await;
    let job_b = create_job(&e, t, "job_b", "Job B").await;
    add_activity_overlays(&e, t, job_a).await;
    add_activity_overlays(&e, t, job_b).await;

    add_cases(&e, t, job_a, 0, 1).await;
    add_cases(&e, t, job_b, 0, 4).await;

    let mut canonical = [job_a, job_b];
    canonical.sort();
    let canonical_ids: Vec<String> = canonical.iter().map(|id| id.to_string()).collect();
    let canonical_json = json!(canonical_ids);

    let first = analyse(&e, t).await;
    let recs: Vec<&Value> = first["recommendations"]
        .as_array()
        .expect("recommendations array")
        .iter()
        .filter(|r| r["kind"] == "low_volume_duplicate")
        .collect();
    assert_eq!(recs.len(), 1, "{first}");
    let rec = recs[0];
    assert_eq!(rec["job_ids"], canonical_json, "{rec}");
    assert_eq!(rec["evidence"]["low_job"].as_str(), Some("job_a"), "{rec}");
    assert_eq!(rec["evidence"]["high_job"].as_str(), Some("job_b"), "{rec}");
    assert_eq!(rec["evidence"]["low_volume"].as_i64(), Some(1), "{rec}");
    assert_eq!(rec["evidence"]["high_volume"].as_i64(), Some(4), "{rec}");
    let jobs_ev = rec["evidence"]["jobs"]
        .as_array()
        .expect("evidence.jobs array");
    assert_eq!(jobs_ev.len(), 2, "{rec}");
    for (i, id) in canonical_ids.iter().enumerate() {
        assert_eq!(jobs_ev[i]["id"].as_str(), Some(id.as_str()), "{rec}");
    }
    let first_id = rec["id"].as_str().expect("row id").to_owned();

    // Swap the volumes: job_b is now the low-volume twin. The canonical job_ids key must not
    // change, so the same stored recommendation row is updated.
    sqlx::query("DELETE FROM agent_case WHERE tenant_id = $1")
        .bind(t)
        .execute(&e.owner)
        .await
        .unwrap();
    add_cases(&e, t, job_a, 0, 4).await;
    add_cases(&e, t, job_b, 0, 1).await;

    let second = analyse(&e, t).await;
    let recs2: Vec<&Value> = second["recommendations"]
        .as_array()
        .expect("recommendations array")
        .iter()
        .filter(|r| r["kind"] == "low_volume_duplicate")
        .collect();
    assert_eq!(recs2.len(), 1, "{second}");
    let rec2 = recs2[0];
    assert_eq!(
        rec2["id"].as_str(),
        Some(first_id.as_str()),
        "same stored row across the swap: {rec2}"
    );
    assert_eq!(rec2["job_ids"], canonical_json, "{rec2}");
    assert_eq!(
        rec2["evidence"]["low_job"].as_str(),
        Some("job_b"),
        "{rec2}"
    );
    assert_eq!(
        rec2["evidence"]["high_job"].as_str(),
        Some("job_a"),
        "{rec2}"
    );
    assert_eq!(rec2["evidence"]["low_volume"].as_i64(), Some(1), "{rec2}");
    assert_eq!(rec2["evidence"]["high_volume"].as_i64(), Some(4), "{rec2}");
    let stored: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM authoring_recommendation \
          WHERE tenant_id = $1 AND kind = 'low_volume_duplicate'",
    )
    .bind(t)
    .fetch_one(&e.owner)
    .await
    .unwrap();
    assert_eq!(
        stored, 1,
        "one canonical recommendation row across volume swaps"
    );
}

// ---- M8 additional portfolio branches -----------------------------------------------------------------------

/// Five shared activities (the combine arm that counts shared activities separately from the
/// identical-set shortcut).
const FIVE_SHARED: [(&str, &str, &str); 5] = [
    ("support:order_status", "Order status", "order"),
    ("support:return_item", "Return item", "case"),
    ("support:refund", "Refund", "case"),
    ("support:track_delivery", "Track delivery", "delivery"),
    ("support:update_address", "Update address", "case"),
];

/// A tenant with a tenant_admin `sub`.
async fn tenant_as(e: &common::TestEnv, sub: &str) -> Uuid {
    let t = Uuid::new_v4();
    insert_tenant(&e.owner, t, &format!("Portfolio {t}")).await;
    insert_user(&e.owner, sub, t, "tenant_admin").await;
    licence_active(&e.owner, t).await;
    t
}

/// Run the portfolio analysis as `sub` in tenant `t`.
async fn analyse_as(e: &common::TestEnv, t: Uuid, sub: &str) -> Value {
    let admin = person(sub, &[]);
    let (s, body) = send(
        &e.app,
        in_tenant(
            json(
                "POST",
                "/api/authoring/portfolio/analyse",
                Some(&admin),
                json!({}),
            ),
            t,
        ),
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{body}");
    body
}

/// `audit_event` and `draft_ledger` rows of `t` (the portfolio analysis writes neither).
async fn audit_and_ledger_snapshot(e: &common::TestEnv, t: Uuid) -> (Vec<Value>, Vec<Value>) {
    let audits: Vec<Value> = sqlx::query_scalar(
        "SELECT to_jsonb(a) FROM audit_event a WHERE a.tenant_id = $1 ORDER BY a.id",
    )
    .bind(t)
    .fetch_all(&e.owner)
    .await
    .unwrap();
    let ledgers: Vec<Value> = sqlx::query_scalar(
        "SELECT to_jsonb(l) FROM draft_ledger l WHERE l.tenant_id = $1 ORDER BY l.id",
    )
    .bind(t)
    .fetch_all(&e.owner)
    .await
    .unwrap();
    (audits, ledgers)
}

/// The combine arm requiring at least 5 shared activities AND Jaccard >= 0.6: 5 shared plus one
/// unique activity each (5/7) combines; two more unique activities each (5/11) stops combining.
#[tokio::test]
async fn combine_uses_five_shared_and_jaccard_overlap_threshold() {
    let e = common::env().await;
    let t = tenant(&e).await;
    let job_a = create_job(&e, t, "job_a", "Job A").await;
    let job_b = create_job(&e, t, "job_b", "Job B").await;
    for &(key, label, object) in &FIVE_SHARED {
        add_activity_overlay(&e, t, job_a, key, "support", label, object).await;
        add_activity_overlay(&e, t, job_b, key, "support", label, object).await;
    }
    // one unique activity each: shared 5, union 7, Jaccard 5/7 >= 0.6, sets not identical
    add_activity_overlay(
        &e,
        t,
        job_a,
        "support:only_a1",
        "support",
        "Only A1",
        "case",
    )
    .await;
    add_activity_overlay(
        &e,
        t,
        job_b,
        "support:only_b1",
        "support",
        "Only B1",
        "case",
    )
    .await;

    let body = analyse(&e, t).await;
    let combines: Vec<&Value> = body["recommendations"]
        .as_array()
        .expect("recommendations array")
        .iter()
        .filter(|r| r["kind"] == "combine")
        .collect();
    assert_eq!(combines.len(), 1, "{body}");
    let rec = combines[0];
    let shared: Vec<&str> = rec["evidence"]["shared_activities"]
        .as_array()
        .expect("shared_activities")
        .iter()
        .filter_map(Value::as_str)
        .collect();
    assert_eq!(shared.len(), 5, "{rec}");
    let overlap = rec["evidence"]["activity_overlap"]
        .as_f64()
        .expect("activity_overlap");
    assert!(
        (overlap - 5.0 / 7.0).abs() < 0.001,
        "Jaccard of 5 shared among 6+6 is 5/7: {overlap}"
    );

    // two more unique activities each: shared 5, union 11, Jaccard 5/11 < 0.6 -> no combine
    for (job, tag) in [(job_a, "a"), (job_b, "b")] {
        for i in [2, 3] {
            let key = format!("support:only_{tag}{i}");
            add_activity_overlay(&e, t, job, &key, "support", "Unique", "case").await;
        }
    }
    let after = analyse(&e, t).await;
    assert!(
        !after["recommendations"]
            .as_array()
            .expect("recommendations array")
            .iter()
            .any(|r| r["kind"] == "combine"),
        "below the Jaccard threshold the pair no longer combines: {after}"
    );
    let open: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM authoring_recommendation \
          WHERE tenant_id = $1 AND kind = 'combine' AND status = 'open'",
    )
    .bind(t)
    .fetch_one(&e.owner)
    .await
    .unwrap();
    assert_eq!(open, 0, "the stale combine recommendation is closed");
}

/// Fewer than 5 shared activities: Jaccard 4/6 >= 0.6 is not enough when the sets differ.
#[tokio::test]
async fn combine_below_five_shared_never_combines() {
    let e = common::env().await;
    let t = tenant(&e).await;
    let job_a = create_job(&e, t, "job_a", "Job A").await;
    let job_b = create_job(&e, t, "job_b", "Job B").await;
    for &(key, label, object) in FIVE_SHARED.iter().take(4) {
        add_activity_overlay(&e, t, job_a, key, "support", label, object).await;
        add_activity_overlay(&e, t, job_b, key, "support", label, object).await;
    }
    add_activity_overlay(
        &e,
        t,
        job_a,
        "support:extra_a",
        "support",
        "Extra A",
        "case",
    )
    .await;
    add_activity_overlay(
        &e,
        t,
        job_b,
        "support:extra_b",
        "support",
        "Extra B",
        "case",
    )
    .await;
    let body = analyse(&e, t).await;
    assert!(
        !body["recommendations"]
            .as_array()
            .expect("recommendations array")
            .iter()
            .any(|r| r["kind"] == "combine"),
        "4 shared activities never combine when the sets differ: {body}"
    );
}

/// Overlapping activities but disjoint departments: never combine (and no low-volume duplicate).
#[tokio::test]
async fn disjoint_departments_never_combine() {
    let e = common::env().await;
    let t = tenant(&e).await;
    let job_a = create_job(&e, t, "job_a", "Job A").await;
    let job_b = create_job(&e, t, "job_b", "Job B").await;
    for &(key, label, object) in &FIVE_SHARED {
        add_activity_overlay(&e, t, job_a, key, "support", label, object).await;
        add_activity_overlay(&e, t, job_b, key, "support", label, object).await;
    }
    set_selection(&e, t, job_a, &[platform::DEPARTMENT_LAYER]).await;
    set_selection(&e, t, job_b, &["industry_dept/retail/billing"]).await;
    // unequal case volume too: low_volume_duplicate requires the similarity branch
    add_cases(&e, t, job_a, 0, 1).await;
    add_cases(&e, t, job_b, 0, 4).await;

    let body = analyse(&e, t).await;
    let recs = body["recommendations"]
        .as_array()
        .expect("recommendations array");
    assert!(
        !recs.iter().any(|r| r["kind"] == "combine"),
        "disjoint departments never combine: {body}"
    );
    assert!(
        !recs.iter().any(|r| r["kind"] == "low_volume_duplicate"),
        "no low-volume duplicate without the similarity branch: {body}"
    );
}

/// A tenant with no jobs produces no recommendations.
#[tokio::test]
async fn empty_tenant_returns_no_recommendations() {
    let e = common::env().await;
    let t = tenant(&e).await;
    let body = analyse(&e, t).await;
    assert_eq!(body["recommendations"], json!([]), "{body}");
    let rows: i64 =
        sqlx::query_scalar("SELECT count(*) FROM authoring_recommendation WHERE tenant_id = $1")
            .bind(t)
            .fetch_one(&e.owner)
            .await
            .unwrap();
    assert_eq!(rows, 0, "an empty tenant writes no recommendation rows");
}

/// `low_volume_duplicate` ratio boundary: 1 vs 2 is not 3x (none), 1 vs 3 is exactly 3x (yes).
#[tokio::test]
async fn low_volume_duplicate_boundary_ratio() {
    let e = common::env().await;
    let t = tenant(&e).await;
    let job_a = create_job(&e, t, "job_a", "Job A").await;
    let job_b = create_job(&e, t, "job_b", "Job B").await;
    add_activity_overlays(&e, t, job_a).await;
    add_activity_overlays(&e, t, job_b).await;

    // 1 vs 2: 1 * 3 > 2 -> no low-volume duplicate (the pair still combines)
    add_cases(&e, t, job_a, 0, 1).await;
    add_cases(&e, t, job_b, 0, 2).await;
    let first = analyse(&e, t).await;
    let recs = first["recommendations"]
        .as_array()
        .expect("recommendations array");
    assert!(recs.iter().any(|r| r["kind"] == "combine"), "{first}");
    assert!(
        !recs.iter().any(|r| r["kind"] == "low_volume_duplicate"),
        "1 vs 2 is below the 3x ratio: {first}"
    );

    // 1 vs 3: exactly 3x -> low-volume duplicate
    add_cases(&e, t, job_b, 2, 1).await;
    let second = analyse(&e, t).await;
    let lows: Vec<&Value> = second["recommendations"]
        .as_array()
        .expect("recommendations array")
        .iter()
        .filter(|r| r["kind"] == "low_volume_duplicate")
        .collect();
    assert_eq!(lows.len(), 1, "{second}");
    assert_eq!(lows[0]["evidence"]["low_volume"], json!(1), "{second}");
    assert_eq!(lows[0]["evidence"]["high_volume"], json!(3), "{second}");
}

/// Recommendations are tenant-scoped: tenant B's analysis names only B's jobs and never updates
/// tenant A's recommendation rows.
#[tokio::test]
async fn portfolio_recommendations_are_tenant_isolated() {
    let e = common::env().await;
    let t_a = tenant(&e).await;
    let sub_b = format!("u-admin-{}", Uuid::new_v4().simple());
    let t_b = tenant_as(&e, &sub_b).await;

    let a1 = create_job(&e, t_a, "job_a1", "Job A1").await;
    let a2 = create_job(&e, t_a, "job_a2", "Job A2").await;
    let b1 = create_job(&e, t_b, "job_b1", "Job B1").await;
    let b2 = create_job(&e, t_b, "job_b2", "Job B2").await;
    for job in [a1, a2] {
        add_activity_overlays(&e, t_a, job).await;
    }
    for job in [b1, b2] {
        add_activity_overlays(&e, t_b, job).await;
    }

    let body_a = analyse(&e, t_a).await;
    let a_ids = [a1.to_string(), a2.to_string()];
    let recs_a = body_a["recommendations"]
        .as_array()
        .expect("recommendations array");
    assert_eq!(
        recs_a.iter().filter(|r| r["kind"] == "combine").count(),
        1,
        "{body_a}"
    );
    for r in recs_a {
        for id in r["job_ids"].as_array().expect("job_ids array") {
            let s = id.as_str().expect("job id string");
            assert!(
                a_ids.iter().any(|x| x.as_str() == s),
                "tenant A recommendation names only tenant A jobs: {r}"
            );
        }
    }
    let a_rows_before: Vec<Value> = sqlx::query_scalar(
        "SELECT to_jsonb(r) FROM authoring_recommendation r WHERE r.tenant_id = $1 ORDER BY r.id",
    )
    .bind(t_a)
    .fetch_all(&e.owner)
    .await
    .unwrap();
    assert!(
        !a_rows_before.is_empty(),
        "tenant A has recommendation rows"
    );

    let body_b = analyse_as(&e, t_b, &sub_b).await;
    let b_ids = [b1.to_string(), b2.to_string()];
    let recs_b = body_b["recommendations"]
        .as_array()
        .expect("recommendations array");
    assert_eq!(
        recs_b.iter().filter(|r| r["kind"] == "combine").count(),
        1,
        "{body_b}"
    );
    for r in recs_b {
        for id in r["job_ids"].as_array().expect("job_ids array") {
            let s = id.as_str().expect("job id string");
            assert!(
                b_ids.iter().any(|x| x.as_str() == s),
                "tenant B recommendation names only tenant B jobs: {r}"
            );
        }
        for a in &a_ids {
            assert!(
                !r["evidence"].to_string().contains(a.as_str()),
                "tenant B evidence never names tenant A job {a}: {r}"
            );
        }
    }
    // tenant A's recommendation rows are untouched by tenant B's analysis
    let a_rows_after: Vec<Value> = sqlx::query_scalar(
        "SELECT to_jsonb(r) FROM authoring_recommendation r WHERE r.tenant_id = $1 ORDER BY r.id",
    )
    .bind(t_a)
    .fetch_all(&e.owner)
    .await
    .unwrap();
    assert_eq!(
        a_rows_before, a_rows_after,
        "tenant B analysis never modifies tenant A recommendations"
    );
    let b_rows: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM authoring_recommendation WHERE tenant_id = $1 AND status = 'open'",
    )
    .bind(t_b)
    .fetch_one(&e.owner)
    .await
    .unwrap();
    assert!(b_rows > 0, "tenant B owns its own recommendation rows");
}

/// Archived jobs are excluded from the analysis: two otherwise identical jobs do not combine once
/// one is archived, and no recommendation names it.
#[tokio::test]
async fn archived_job_excluded_from_combine() {
    let e = common::env().await;
    let t = tenant(&e).await;
    let job_a = create_job(&e, t, "job_a", "Job A").await;
    let job_b = create_job(&e, t, "job_b", "Job B").await;
    let job_c = create_job(&e, t, "job_c", "Job C").await;
    add_activity_overlays(&e, t, job_a).await;
    add_activity_overlays(&e, t, job_b).await;
    // job_c is unrelated to job_a
    add_activity_overlay(&e, t, job_c, "support:other", "support", "Other", "case").await;
    sqlx::query(
        "UPDATE jobs SET status = 'archived', archived_at = now() \
          WHERE tenant_id = $1 AND id = $2",
    )
    .bind(t)
    .bind(job_b)
    .execute(&e.owner)
    .await
    .unwrap();

    let body = analyse(&e, t).await;
    let recs = body["recommendations"]
        .as_array()
        .expect("recommendations array");
    assert!(
        !recs.iter().any(|r| r["kind"] == "combine"),
        "an archived job is excluded from combine: {body}"
    );
    let archived = job_b.to_string();
    assert!(
        recs.iter()
            .all(|r| !r["job_ids"].to_string().contains(archived.as_str())),
        "no recommendation names the archived job: {body}"
    );
}

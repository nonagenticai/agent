//! Tenant-isolation tests (audit H1) for the Job Authoring Assistant.
//!
//! Every `authoring_*` table carries RLS `tenant_isolation`. These tests prove the routes are scoped to the
//! caller's tenant: tenant B's admin cannot see or write tenant A's session, artifact, question, proposal or
//! job, and tenant A's own admin still gets 422 `invalid_attachment` for attachments that do not belong to the
//! session. Fixtures and assertions use the owner pool (RLS bypassed); requests go through the real router.
use crate::common;
use crate::common::platform;
use axum::body::Body;
use axum::http::{Request, StatusCode};
use common::{insert_tenant, insert_user, licence_active, person, send};
use serde_json::{Value, json};
use uuid::Uuid;

const BOUNDARY: &str = "authoring-isolation-boundary";

fn in_tenant(mut r: Request<Body>, t: Uuid) -> Request<Body> {
    r.headers_mut()
        .insert("x-active-tenant-id", t.to_string().parse().unwrap());
    r
}

/// A tenant with a tenant_admin `sub` and a fresh active licence verdict.
async fn tenant_admin(e: &common::TestEnv, label: &str, sub: &str) -> (Uuid, String) {
    let tenant = Uuid::new_v4();
    insert_tenant(&e.owner, tenant, &format!("{label} {tenant}")).await;
    insert_user(&e.owner, sub, tenant, "tenant_admin").await;
    licence_active(&e.owner, tenant).await;
    (tenant, person(sub, &[]))
}

async fn insert_session(e: &common::TestEnv, tenant: Uuid, created_by: &str, title: &str) -> Uuid {
    sqlx::query_scalar(
        "INSERT INTO authoring_session (tenant_id, created_by, title, scope) \
         VALUES ($1, $2, $3, 'create') RETURNING id",
    )
    .bind(tenant)
    .bind(created_by)
    .bind(title)
    .fetch_one(&e.owner)
    .await
    .expect("insert authoring_session")
}

async fn insert_artifact(
    e: &common::TestEnv,
    tenant: Uuid,
    session_id: Uuid,
    file_name: &str,
) -> Uuid {
    sqlx::query_scalar(
        "INSERT INTO authoring_artifact \
         (tenant_id, session_id, file_name, ext, bytes, state, passages) \
         VALUES ($1, $2, $3, 'txt', 5, 'stored', '[]') RETURNING id",
    )
    .bind(tenant)
    .bind(session_id)
    .bind(file_name)
    .fetch_one(&e.owner)
    .await
    .expect("insert authoring_artifact")
}

async fn insert_question(
    e: &common::TestEnv,
    tenant: Uuid,
    session_id: Uuid,
    prompt: &str,
) -> Uuid {
    sqlx::query_scalar(
        "INSERT INTO authoring_question (tenant_id, session_id, field, prompt, blocking) \
         VALUES ($1, $2, 'department', $3, true) RETURNING id",
    )
    .bind(tenant)
    .bind(session_id)
    .bind(prompt)
    .fetch_one(&e.owner)
    .await
    .expect("insert authoring_question")
}

/// An open `selection` proposal of `session_id` targeting `job_id`.
async fn insert_selection_proposal(
    e: &common::TestEnv,
    tenant: Uuid,
    session_id: Uuid,
    job_id: Uuid,
) -> Uuid {
    let selection = json!({
        "profile": platform::PROFILE,
        "industry": platform::INDUSTRY,
        "departments": [platform::DEPARTMENT_LAYER],
        "areas": [platform::AREA],
        "dimensions": {"channel": ["chat"]},
        "region": "eu",
    });
    sqlx::query_scalar(
        "INSERT INTO authoring_proposal \
            (tenant_id, session_id, job_id, kind, area, page, target_kind, payload) \
         VALUES ($1, $2, $3, 'selection', 'selection', 'J14', 'selection', $4) RETURNING id",
    )
    .bind(tenant)
    .bind(session_id)
    .bind(job_id)
    .bind(json!({"selection": selection}))
    .fetch_one(&e.owner)
    .await
    .expect("insert authoring_proposal")
}

/// A job of `tenant` created through `POST /api/jobs` from the platform template (creates its `job_target`).
async fn create_job(e: &common::TestEnv, tenant: Uuid, key: &str, label: &str) -> Uuid {
    let template = format!("{}@v{}", platform::JOB_LAYER, platform::VERSION);
    let (s, b) = send(
        &e.app,
        in_tenant(
            common::json(
                "POST",
                "/api/jobs",
                Some(&common::super_admin()),
                json!({"template": template, "key": key, "label": label}),
            ),
            tenant,
        ),
    )
    .await;
    assert_eq!(s, StatusCode::CREATED, "create job {key}: {b}");
    sqlx::query_scalar("SELECT id FROM jobs WHERE tenant_id = $1 AND key = $2")
        .bind(tenant)
        .bind(key)
        .fetch_one(&e.owner)
        .await
        .expect("job row")
}

/// One multipart `file` part upload to an authoring session.
fn upload_req(uri: &str, token: &str, file_name: &str, data: &[u8]) -> Request<Body> {
    let mut body = Vec::new();
    body.extend_from_slice(format!("--{BOUNDARY}\r\n").as_bytes());
    body.extend_from_slice(
        format!(
            "Content-Disposition: form-data; name=\"file\"; filename=\"{file_name}\"\r\n\
             Content-Type: application/octet-stream\r\n\r\n"
        )
        .as_bytes(),
    );
    body.extend_from_slice(data);
    body.extend_from_slice(b"\r\n");
    body.extend_from_slice(format!("--{BOUNDARY}--\r\n").as_bytes());
    Request::post(uri)
        .header(
            "content-type",
            format!("multipart/form-data; boundary={BOUNDARY}"),
        )
        .header("authorization", format!("Bearer {token}"))
        .body(Body::from(body))
        .unwrap()
}

/// Tenant A: admin + two sessions (target and other), one artifact on each, one open blocking question and one
/// open selection proposal targeting a job. Tenant B: admin + one session with one artifact.
struct World {
    e: common::TestEnv,
    a_tenant: Uuid,
    b_tenant: Uuid,
    a_admin: String,
    b_admin: String,
    a_session: Uuid,
    a_other_session: Uuid,
    a_artifact: Uuid,
    a_other_artifact: Uuid,
    b_session: Uuid,
    b_artifact: Uuid,
    a_question: Uuid,
    a_job: Uuid,
    a_proposal: Uuid,
}

async fn world() -> World {
    let e = common::env().await;
    let (a_tenant, a_admin) = tenant_admin(&e, "Isolation A", "u-admin-a").await;
    let (b_tenant, b_admin) = tenant_admin(&e, "Isolation B", "u-admin-b").await;

    let a_session = insert_session(&e, a_tenant, "u-admin-a", "A session").await;
    let a_other_session = insert_session(&e, a_tenant, "u-admin-a", "A other session").await;
    let a_artifact = insert_artifact(&e, a_tenant, a_session, "a.txt").await;
    let a_other_artifact = insert_artifact(&e, a_tenant, a_other_session, "a-other.txt").await;

    let b_session = insert_session(&e, b_tenant, "u-admin-b", "B session").await;
    let b_artifact = insert_artifact(&e, b_tenant, b_session, "b.txt").await;

    let a_question =
        insert_question(&e, a_tenant, a_session, "Which department handles refunds?").await;
    let a_job = create_job(&e, a_tenant, "job_a", "A Job").await;
    let a_proposal = insert_selection_proposal(&e, a_tenant, a_session, a_job).await;

    World {
        e,
        a_tenant,
        b_tenant,
        a_admin,
        b_admin,
        a_session,
        a_other_session,
        a_artifact,
        a_other_artifact,
        b_session,
        b_artifact,
        a_question,
        a_job,
        a_proposal,
    }
}

/// Audit H1: tenant B's admin cannot read or mutate tenant A's authoring session, attachment, question,
/// proposal or job through any authoring route. Every cross-tenant id answers 404 (or 404
/// `authoring_proposal_not_found` for accept) and leaves tenant A's rows unchanged.
#[tokio::test]
async fn cross_tenant_authoring_routes_answer_404_and_write_nothing() {
    let w = world().await;
    let app = &w.e.app;

    // sanity: tenant A's admin reads its own session, artifact, open question and open proposal
    let (s, view) = send(
        app,
        common::get(
            &format!("/api/authoring/sessions/{}", w.a_session),
            Some(&w.a_admin),
        ),
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{view}");
    assert_eq!(
        view["session"]["id"],
        json!(w.a_session.to_string()),
        "{view}"
    );
    assert_eq!(
        view["artifacts"].as_array().map(Vec::len),
        Some(1),
        "{view}"
    );
    assert_eq!(
        view["artifacts"][0]["id"],
        json!(w.a_artifact.to_string()),
        "{view}"
    );
    assert_eq!(
        view["questions"].as_array().map(Vec::len),
        Some(1),
        "{view}"
    );
    assert_eq!(
        view["questions"][0]["id"],
        json!(w.a_question.to_string()),
        "{view}"
    );
    assert_eq!(
        view["proposals"].as_array().map(Vec::len),
        Some(1),
        "{view}"
    );
    assert_eq!(
        view["proposals"][0]["id"],
        json!(w.a_proposal.to_string()),
        "{view}"
    );
    let proposal_job: Option<Uuid> =
        sqlx::query_scalar("SELECT job_id FROM authoring_proposal WHERE id = $1")
            .bind(w.a_proposal)
            .fetch_one(&w.e.owner)
            .await
            .unwrap();
    assert_eq!(proposal_job, Some(w.a_job), "A's proposal targets A's job");

    // Snapshot A's job configuration before B's attempts.
    let jobs_before: Vec<Value> =
        sqlx::query_scalar("SELECT to_jsonb(j) FROM jobs j WHERE j.tenant_id = $1 ORDER BY j.id")
            .bind(w.a_tenant)
            .fetch_all(&w.e.owner)
            .await
            .unwrap();
    let targets_before: Vec<Value> = sqlx::query_scalar(
        "SELECT to_jsonb(x) FROM job_target x WHERE x.tenant_id = $1 ORDER BY x.job_id",
    )
    .bind(w.a_tenant)
    .fetch_all(&w.e.owner)
    .await
    .unwrap();
    assert_eq!(targets_before.len(), 1, "A's job has its job_target");

    let a_session_id = w.a_session.to_string();
    let a_other_session_id = w.a_other_session.to_string();
    let b_session_id = w.b_session.to_string();

    // 1. GET /api/authoring/sessions as B never lists A's session.
    let (s, body) = send(
        app,
        common::get("/api/authoring/sessions", Some(&w.b_admin)),
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{body}");
    let sessions = body["sessions"].as_array().expect("sessions array");
    let ids: Vec<&str> = sessions.iter().filter_map(|x| x["id"].as_str()).collect();
    assert!(
        !ids.contains(&a_session_id.as_str()),
        "B's session list named A's session: {body}"
    );
    assert!(
        !ids.contains(&a_other_session_id.as_str()),
        "B's session list named A's other session: {body}"
    );
    assert_eq!(
        ids,
        vec![b_session_id.as_str()],
        "B sees exactly its own session: {body}"
    );

    // 2. GET /api/authoring/sessions/{A} -> 404 authoring_session_not_found.
    let (s, b) = send(
        app,
        common::get(
            &format!("/api/authoring/sessions/{}", w.a_session),
            Some(&w.b_admin),
        ),
    )
    .await;
    assert_eq!(s, StatusCode::NOT_FOUND, "{b}");
    assert_eq!(
        b["error"]["code"],
        json!("authoring_session_not_found"),
        "{b}"
    );

    // 3. POST /api/authoring/sessions/{A}/messages -> 404, no turns/usage written for A.
    let (s, b) = send(
        app,
        common::json(
            "POST",
            &format!("/api/authoring/sessions/{}/messages", w.a_session),
            Some(&w.b_admin),
            json!({"text": "hello from B", "attachments": [], "stream": false}),
        ),
    )
    .await;
    assert_eq!(s, StatusCode::NOT_FOUND, "{b}");
    assert_eq!(
        b["error"]["code"],
        json!("authoring_session_not_found"),
        "{b}"
    );
    let turns: i64 =
        sqlx::query_scalar("SELECT count(*) FROM authoring_turn WHERE session_id = $1")
            .bind(w.a_session)
            .fetch_one(&w.e.owner)
            .await
            .unwrap();
    assert_eq!(turns, 0, "B's message wrote no turn on A's session");
    let all_turns: i64 = sqlx::query_scalar("SELECT count(*) FROM authoring_turn")
        .fetch_one(&w.e.owner)
        .await
        .unwrap();
    assert_eq!(all_turns, 0, "B's message persisted no turn at all");
    let usage_a: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM usage_event WHERE tenant_id = $1 AND source = 'authoring'",
    )
    .bind(w.a_tenant)
    .fetch_one(&w.e.owner)
    .await
    .unwrap();
    assert_eq!(
        usage_a, 0,
        "B's message metered no authoring usage for A's tenant"
    );
    let all_usage: i64 =
        sqlx::query_scalar("SELECT count(*) FROM usage_event WHERE source = 'authoring'")
            .fetch_one(&w.e.owner)
            .await
            .unwrap();
    assert_eq!(all_usage, 0, "B's message metered no authoring usage");

    // 4. POST /api/authoring/sessions/{A}/attachments (multipart txt) -> 404.
    let (s, b) = send(
        app,
        upload_req(
            &format!("/api/authoring/sessions/{}/attachments", w.a_session),
            &w.b_admin,
            "note.txt",
            b"hello",
        ),
    )
    .await;
    assert_eq!(s, StatusCode::NOT_FOUND, "{b}");
    assert_eq!(
        b["error"]["code"],
        json!("authoring_session_not_found"),
        "{b}"
    );
    let artifacts: i64 =
        sqlx::query_scalar("SELECT count(*) FROM authoring_artifact WHERE session_id = $1")
            .bind(w.a_session)
            .fetch_one(&w.e.owner)
            .await
            .unwrap();
    assert_eq!(artifacts, 1, "B's upload added no artifact to A's session");
    let leaf: Option<Uuid> =
        sqlx::query_scalar("SELECT leaf_store_id FROM authoring_session WHERE id = $1")
            .bind(w.a_session)
            .fetch_one(&w.e.owner)
            .await
            .unwrap();
    assert!(
        leaf.is_none(),
        "B's upload created no leaf store on A's session"
    );

    // 5. GET /api/authoring/sessions/{A}/questions -> 404.
    let (s, b) = send(
        app,
        common::get(
            &format!("/api/authoring/sessions/{}/questions", w.a_session),
            Some(&w.b_admin),
        ),
    )
    .await;
    assert_eq!(s, StatusCode::NOT_FOUND, "{b}");
    assert_eq!(
        b["error"]["code"],
        json!("authoring_session_not_found"),
        "{b}"
    );

    // 6. POST /api/authoring/sessions/{A}/questions/{q}/answer -> 404, A's question unchanged.
    let (s, b) = send(
        app,
        common::json(
            "POST",
            &format!(
                "/api/authoring/sessions/{}/questions/{}/answer",
                w.a_session, w.a_question
            ),
            Some(&w.b_admin),
            json!({"answer": "answered by B"}),
        ),
    )
    .await;
    assert_eq!(s, StatusCode::NOT_FOUND, "{b}");
    assert_eq!(
        b["error"]["code"],
        json!("authoring_session_not_found"),
        "{b}"
    );
    let q: (String, Option<String>, Option<String>, bool) = sqlx::query_as(
        "SELECT state, answer, answered_by, answered_at IS NOT NULL \
           FROM authoring_question WHERE id = $1",
    )
    .bind(w.a_question)
    .fetch_one(&w.e.owner)
    .await
    .unwrap();
    assert_eq!(
        q,
        ("asked".to_string(), None, None, false),
        "A's question is unchanged"
    );

    // 7. POST /api/authoring/proposals/{A_proposal}/accept as B -> 404 authoring_proposal_not_found,
    //    A's proposal stays open, no job_target/job change.
    let (s, b) = send(
        app,
        common::json(
            "POST",
            &format!("/api/authoring/proposals/{}/accept", w.a_proposal),
            Some(&w.b_admin),
            json!({}),
        ),
    )
    .await;
    assert_eq!(s, StatusCode::NOT_FOUND, "{b}");
    assert_eq!(
        b["error"]["code"],
        json!("authoring_proposal_not_found"),
        "{b}"
    );
    let p: (String, Option<String>, Option<i64>, bool) = sqlx::query_as(
        "SELECT state, accepted_by, ledger_id, accepted_at IS NOT NULL \
           FROM authoring_proposal WHERE id = $1",
    )
    .bind(w.a_proposal)
    .fetch_one(&w.e.owner)
    .await
    .unwrap();
    assert_eq!(
        p,
        ("open".to_string(), None, None, false),
        "A's proposal stays open"
    );
    let jobs_after: Vec<Value> =
        sqlx::query_scalar("SELECT to_jsonb(j) FROM jobs j WHERE j.tenant_id = $1 ORDER BY j.id")
            .bind(w.a_tenant)
            .fetch_all(&w.e.owner)
            .await
            .unwrap();
    assert_eq!(jobs_before, jobs_after, "A's jobs are unchanged");
    let targets_after: Vec<Value> = sqlx::query_scalar(
        "SELECT to_jsonb(x) FROM job_target x WHERE x.tenant_id = $1 ORDER BY x.job_id",
    )
    .bind(w.a_tenant)
    .fetch_all(&w.e.owner)
    .await
    .unwrap();
    assert_eq!(targets_before, targets_after, "A's job_target is unchanged");
    let b_jobs: i64 = sqlx::query_scalar("SELECT count(*) FROM jobs WHERE tenant_id = $1")
        .bind(w.b_tenant)
        .fetch_one(&w.e.owner)
        .await
        .unwrap();
    assert_eq!(b_jobs, 0, "B's accept attempt created no job for B");

    // 8. POST /api/authoring/sessions/{A}/proposals as B -> 404.
    let (s, b) = send(
        app,
        common::json(
            "POST",
            &format!("/api/authoring/sessions/{}/proposals", w.a_session),
            Some(&w.b_admin),
            json!({"industry": "retail", "department": "customer_service"}),
        ),
    )
    .await;
    assert_eq!(s, StatusCode::NOT_FOUND, "{b}");
    assert_eq!(
        b["error"]["code"],
        json!("authoring_session_not_found"),
        "{b}"
    );
    let proposals: i64 =
        sqlx::query_scalar("SELECT count(*) FROM authoring_proposal WHERE session_id = $1")
            .bind(w.a_session)
            .fetch_one(&w.e.owner)
            .await
            .unwrap();
    assert_eq!(
        proposals, 1,
        "B's draft request added no proposal to A's session"
    );
}

/// Audit H1: a session's own tenant admin cannot attach an artifact that belongs to a different session, to
/// another tenant, or does not exist: 422 `invalid_attachment` before any turn is persisted.
#[tokio::test]
async fn attachment_ownership_rejections_are_422_and_persist_no_turn() {
    let w = world().await;
    let app = &w.e.app;
    let uri = format!("/api/authoring/sessions/{}/messages", w.a_session);

    let cases: [(&str, Uuid); 3] = [
        (
            "artifact of another session in the same tenant",
            w.a_other_artifact,
        ),
        ("artifact of another tenant", w.b_artifact),
        ("random uuid", Uuid::new_v4()),
    ];
    for (what, artifact) in cases {
        let (s, b) = send(
            app,
            common::json(
                "POST",
                &uri,
                Some(&w.a_admin),
                json!({"text": "see attached", "attachments": [artifact], "stream": false}),
            ),
        )
        .await;
        assert_eq!(s, StatusCode::UNPROCESSABLE_ENTITY, "{what}: {b}");
        assert_eq!(
            b["error"]["code"],
            json!("invalid_attachment"),
            "{what}: {b}"
        );
    }

    // No admin or assistant turn, no metered usage, and the turn slot was never claimed.
    let turns: i64 =
        sqlx::query_scalar("SELECT count(*) FROM authoring_turn WHERE session_id = $1")
            .bind(w.a_session)
            .fetch_one(&w.e.owner)
            .await
            .unwrap();
    assert_eq!(turns, 0, "refused attachments persisted no turn");
    let usage: i64 =
        sqlx::query_scalar("SELECT count(*) FROM usage_event WHERE source = 'authoring'")
            .fetch_one(&w.e.owner)
            .await
            .unwrap();
    assert_eq!(usage, 0, "refused attachments metered no usage");
    let claimed: bool = sqlx::query_scalar(
        "SELECT turn_started_at IS NOT NULL FROM authoring_session WHERE id = $1",
    )
    .bind(w.a_session)
    .fetch_one(&w.e.owner)
    .await
    .unwrap();
    assert!(!claimed, "the session turn slot was not claimed");

    // The session still owns exactly its one seeded artifact.
    let artifacts: i64 =
        sqlx::query_scalar("SELECT count(*) FROM authoring_artifact WHERE session_id = $1")
            .bind(w.a_session)
            .fetch_one(&w.e.owner)
            .await
            .unwrap();
    assert_eq!(artifacts, 1, "no artifact rows were added");
}

const SHARED_ACTIVITIES: [(&str, &str, &str); 4] = [
    ("support:order_status", "Order status", "order"),
    ("support:return_item", "Return item", "case"),
    ("support:refund", "Refund", "case"),
    ("support:track_delivery", "Track delivery", "delivery"),
];

/// Give `job` the shared activity overlays so a pair of such jobs yields a `combine` recommendation.
async fn add_activity_overlays(e: &common::TestEnv, tenant: Uuid, job: Uuid) {
    for (key, label, object) in SHARED_ACTIVITIES {
        let item = json!({
            "key": key,
            "stage": "support",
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
        .bind(tenant)
        .bind(job)
        .bind(key)
        .bind(&item)
        .execute(&e.owner)
        .await
        .unwrap();
    }
}

async fn analyse(e: &common::TestEnv, token: &str) -> Value {
    let (s, body) = send(
        &e.app,
        common::json(
            "POST",
            "/api/authoring/portfolio/analyse",
            Some(token),
            json!({}),
        ),
    )
    .await;
    assert_eq!(s, StatusCode::OK, "portfolio analyse: {body}");
    body
}

/// Audit H1: `POST /api/authoring/portfolio/analyse` as tenant B over two tenants whose jobs share the same
/// activities and departments returns only B's jobs/recommendations and never names or updates A's job ids or
/// A's stored recommendations.
#[tokio::test]
async fn portfolio_analyse_never_reads_or_writes_another_tenants_jobs_or_recommendations() {
    let e = common::env().await;
    let (a_tenant, a_admin) = tenant_admin(&e, "Portfolio A", "u-admin-a").await;
    let (b_tenant, b_admin) = tenant_admin(&e, "Portfolio B", "u-admin-b").await;

    let a_job_1 = create_job(&e, a_tenant, "a_job_1", "A Job 1").await;
    let a_job_2 = create_job(&e, a_tenant, "a_job_2", "A Job 2").await;
    add_activity_overlays(&e, a_tenant, a_job_1).await;
    add_activity_overlays(&e, a_tenant, a_job_2).await;

    let b_job_1 = create_job(&e, b_tenant, "b_job_1", "B Job 1").await;
    let b_job_2 = create_job(&e, b_tenant, "b_job_2", "B Job 2").await;
    add_activity_overlays(&e, b_tenant, b_job_1).await;
    add_activity_overlays(&e, b_tenant, b_job_2).await;

    let a_ids: Vec<String> = [a_job_1, a_job_2].iter().map(|id| id.to_string()).collect();
    let b_ids: Vec<String> = [b_job_1, b_job_2].iter().map(|id| id.to_string()).collect();

    // Tenant A's own analysis seeds A's recommendations.
    let a_body = analyse(&e, &a_admin).await;
    let a_recs = a_body["recommendations"]
        .as_array()
        .expect("A recommendations array");
    assert!(
        a_recs.iter().any(|r| r["kind"] == "combine"),
        "tenant A has its own combine advice: {a_body}"
    );
    let a_rows_before: Vec<Value> = sqlx::query_scalar(
        "SELECT to_jsonb(r) FROM authoring_recommendation r WHERE r.tenant_id = $1 ORDER BY r.id",
    )
    .bind(a_tenant)
    .fetch_all(&e.owner)
    .await
    .unwrap();
    assert!(
        !a_rows_before.is_empty(),
        "tenant A's recommendations are stored"
    );

    // Tenant B analyses the same-shaped portfolio.
    let b_body = analyse(&e, &b_admin).await;
    let b_recs = b_body["recommendations"]
        .as_array()
        .expect("B recommendations array");
    assert!(
        !b_recs.is_empty(),
        "tenant B's analysis produced its own recommendations: {b_body}"
    );
    assert!(
        b_recs.iter().any(|r| r["kind"] == "combine"),
        "tenant B has its own combine advice: {b_body}"
    );

    let serialized = b_body.to_string();
    for id in &a_ids {
        assert!(
            !serialized.contains(id.as_str()),
            "B's response named A's job {id}: {b_body}"
        );
    }
    assert!(
        !serialized.contains("A Job"),
        "B's response named A's job labels: {b_body}"
    );
    for rec in b_recs {
        let job_ids = rec["job_ids"].as_array().expect("job_ids array");
        assert!(!job_ids.is_empty(), "{rec}");
        for id in job_ids {
            let id = id.as_str().expect("job id string");
            assert!(
                b_ids.iter().any(|b| b == id),
                "B recommendation names non-B job {id}: {rec}"
            );
        }
        let ev_jobs = rec["evidence"]["jobs"]
            .as_array()
            .expect("evidence.jobs array");
        assert!(!ev_jobs.is_empty(), "{rec}");
        for j in ev_jobs {
            let id = j["id"].as_str().expect("evidence job id");
            assert!(
                b_ids.iter().any(|b| b == id),
                "B evidence names non-B job {id}: {rec}"
            );
            let key = j["key"].as_str().unwrap_or_default();
            assert!(
                key.starts_with("b_job_"),
                "B evidence carries a non-B job key {key}: {rec}"
            );
        }
    }

    // Owner pool: stored B rows reference only B's jobs; A's rows are untouched by B's analysis.
    let b_rows: Vec<Value> = sqlx::query_scalar(
        "SELECT to_jsonb(r) FROM authoring_recommendation r WHERE r.tenant_id = $1 ORDER BY r.id",
    )
    .bind(b_tenant)
    .fetch_all(&e.owner)
    .await
    .unwrap();
    assert!(!b_rows.is_empty(), "B's recommendations were stored");
    for row in &b_rows {
        let job_ids = row["job_ids"].as_array().expect("job_ids array");
        for id in job_ids {
            let id = id.as_str().expect("stored job id");
            assert!(
                b_ids.iter().any(|b| b == id),
                "stored B recommendation names non-B job {id}: {row}"
            );
        }
        let ev_jobs = row["evidence"]["jobs"]
            .as_array()
            .expect("evidence.jobs array");
        for j in ev_jobs {
            let id = j["id"].as_str().expect("stored evidence job id");
            assert!(
                b_ids.iter().any(|b| b == id),
                "stored B evidence names non-B job {id}: {row}"
            );
        }
    }
    let a_rows_after: Vec<Value> = sqlx::query_scalar(
        "SELECT to_jsonb(r) FROM authoring_recommendation r WHERE r.tenant_id = $1 ORDER BY r.id",
    )
    .bind(a_tenant)
    .fetch_all(&e.owner)
    .await
    .unwrap();
    assert_eq!(
        a_rows_before, a_rows_after,
        "B's analysis left A's recommendation rows untouched"
    );
}

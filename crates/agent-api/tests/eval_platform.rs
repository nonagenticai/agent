//! 0315 — the evaluation platform end to end against real Postgres (RLS runtime role `agent_app`, a fresh
//! database per test): instrument/case/metric CRUD with the write-only answer key, the deterministic locked split,
//! human-only digest-bound sign-offs and readiness, run start = resume with append-only attempt errors, the derived
//! report and held-out wall, the judge guard, regrade from a stored trace, and the climb guards (plan and round
//! sign-offs, off-limits, prediction, held-out trace ids, triage, content refusal, stop narrative, McNemar compare).
use crate::common::{self, TestEnv, get, insert_tenant, insert_user, json as req, person, send};
use agent_api::eval::split::{SplitCase, draw_split};
use axum::http::StatusCode;
use serde_json::{Value, json};
use uuid::Uuid;

struct W {
    e: TestEnv,
    tenant: Uuid,
    designer: String,
    admin: String,
    observer: String,
    job: String,
}

async fn world_on(e: TestEnv) -> W {
    let tenant = Uuid::new_v4();
    insert_tenant(&e.owner, tenant, "Eval Tenant").await;
    let job = "eval_job".to_owned();
    sqlx::query(
        "INSERT INTO jobs (tenant_id, key, label, pins, created_by) VALUES ($1, $2, $2, '[]', 'test')",
    )
    .bind(tenant)
    .bind(&job)
    .execute(&e.owner)
    .await
    .unwrap();
    let designer_sub = format!("u-designer-{}", tenant.simple());
    insert_user(&e.owner, &designer_sub, tenant, "job_designer").await;
    let admin_sub = format!("u-admin-{}", tenant.simple());
    insert_user(&e.owner, &admin_sub, tenant, "tenant_admin").await;
    let observer_sub = format!("u-obs-{}", tenant.simple());
    insert_user(&e.owner, &observer_sub, tenant, "tenant_user").await;
    W {
        e,
        tenant,
        designer: person(&designer_sub, &[]),
        admin: person(&admin_sub, &[]),
        observer: person(&observer_sub, &[]),
        job,
    }
}

async fn world() -> W {
    world_on(common::env_bare().await).await
}

/// A world whose tenant services can be registered (the provider keyring is configured).
async fn world_with_keys() -> W {
    world_on(common::env_with(common::services::with_keys).await).await
}

/// A fake OpenAI-chat judge at `/v1/chat/completions`. Answers call `n` with `contents[n]` (the last content
/// once exhausted), recording every request body.
struct FakeJudge {
    seen: std::sync::Arc<std::sync::Mutex<Vec<Value>>>,
    contents: Vec<&'static str>,
    calls: std::sync::atomic::AtomicUsize,
}

async fn fake_chat_judge(
    status: u16,
    contents: Vec<&'static str>,
    model: &'static str,
) -> (String, std::sync::Arc<std::sync::Mutex<Vec<Value>>>) {
    use axum::extract::State as AxState;
    use axum::routing::post;
    use axum::{Json, Router};
    let seen = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
    let state = std::sync::Arc::new(FakeJudge {
        seen: seen.clone(),
        contents,
        calls: std::sync::atomic::AtomicUsize::new(0),
    });
    let app =
        Router::new()
            .route(
                "/v1/chat/completions",
                post(
                    move |AxState(f): AxState<std::sync::Arc<FakeJudge>>,
                          Json(body): Json<Value>| async move {
                        f.seen.lock().unwrap().push(body);
                        let n = f.calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                        let content = f.contents[n.min(f.contents.len() - 1)];
                        let code = axum::http::StatusCode::from_u16(status)
                            .unwrap_or(axum::http::StatusCode::OK);
                        (
                            code,
                            Json(json!({
                                "model": model,
                                "choices": [{"message": {"role": "assistant", "content": content}}],
                                "usage": {"prompt_tokens": 12, "completion_tokens": 5}
                            })),
                        )
                    },
                ),
            )
            .with_state(state);
    let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", l.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(l, app).await.unwrap() });
    (base, seen)
}

fn id(v: &Value) -> &str {
    v["id"].as_str().expect("an id")
}

fn code(v: &Value) -> &str {
    v["error"]["code"].as_str().unwrap_or("")
}

impl W {
    fn base(&self, rest: &str) -> String {
        format!("/api/jobs/{}/evals{rest}", self.job)
    }

    async fn call(&self, tok: &str, method: &str, uri: &str, body: Value) -> (StatusCode, Value) {
        send(&self.e.app, req(method, uri, Some(tok), body)).await
    }

    async fn read(&self, tok: &str, uri: &str) -> (StatusCode, Value) {
        send(&self.e.app, get(uri, Some(tok))).await
    }

    async fn create_instrument(&self, body: Value) -> Value {
        let (s, b) = self
            .call(&self.designer, "POST", &self.base(""), body)
            .await;
        assert_eq!(s, StatusCode::CREATED, "{b}");
        b
    }

    async fn create_case(&self, inst: &Value, body: Value) -> Value {
        let uri = self.base(&format!("/{}/cases", id(inst)));
        let (s, b) = self.call(&self.designer, "POST", &uri, body).await;
        assert_eq!(s, StatusCode::CREATED, "{b}");
        b
    }

    async fn create_metric(&self, inst: &Value, body: Value) -> Value {
        let uri = self.base(&format!("/{}/metrics", id(inst)));
        let (s, b) = self.call(&self.designer, "POST", &uri, body).await;
        assert_eq!(s, StatusCode::CREATED, "{b}");
        b
    }

    async fn draw_split(&self, inst: &Value, seed: &str) -> Value {
        let uri = self.base(&format!("/{}/split", id(inst)));
        let (s, b) = self
            .call(&self.designer, "POST", &uri, json!({ "seed": seed }))
            .await;
        assert_eq!(s, StatusCode::OK, "{b}");
        b
    }

    async fn create_version(&self, inst: &Value, body: Value) -> Value {
        let uri = self.base(&format!("/{}/versions", id(inst)));
        let (s, b) = self.call(&self.designer, "POST", &uri, body).await;
        assert_eq!(s, StatusCode::CREATED, "{b}");
        b
    }

    async fn request_signoff(&self, inst: &Value, gate: &str) -> Value {
        let uri = self.base(&format!("/{}/signoffs", id(inst)));
        let (s, b) = self
            .call(&self.designer, "POST", &uri, json!({ "gate": gate }))
            .await;
        assert_eq!(s, StatusCode::CREATED, "{b}");
        b
    }

    async fn decide(
        &self,
        inst: &Value,
        sid: &str,
        as_tok: &str,
        decision: &str,
    ) -> (StatusCode, Value) {
        let uri = self.base(&format!("/{}/signoffs/{sid}/decide", id(inst)));
        self.call(as_tok, "POST", &uri, json!({ "decision": decision }))
            .await
    }

    async fn approve(&self, inst: &Value, sid: &Value) -> Value {
        // `sid` is either the sign-off object (`{id: …}`) or the bare id string.
        let signoff_id = sid
            .as_str()
            .or_else(|| sid.get("id").and_then(Value::as_str))
            .unwrap_or_else(|| panic!("a sign-off id: {sid}"));
        let (s, b) = self.decide(inst, signoff_id, &self.admin, "approve").await;
        assert_eq!(s, StatusCode::OK, "{b}");
        b
    }

    async fn start_run(&self, inst: &Value, body: Value) -> (StatusCode, Value) {
        let uri = self.base(&format!("/{}/runs", id(inst)));
        self.call(&self.designer, "POST", &uri, body).await
    }

    async fn sign_off_ready(&self, inst: &Value) {
        for gate in ["eval_inputs", "eval_grading"] {
            let so = self.request_signoff(inst, gate).await;
            self.approve(inst, &so["id"]).await;
        }
    }

    async fn run_detail(&self, inst: &Value, run_id: &str) -> Value {
        let (s, b) = self
            .read(
                &self.designer,
                &self.base(&format!("/{}/runs/{run_id}", id(inst))),
            )
            .await;
        assert_eq!(s, StatusCode::OK, "{b}");
        b
    }

    async fn cases(&self, inst: &Value) -> Vec<Value> {
        let (s, b) = self
            .read(&self.designer, &self.base(&format!("/{}/cases", id(inst))))
            .await;
        assert_eq!(s, StatusCode::OK, "{b}");
        b["items"].as_array().cloned().unwrap_or_default()
    }
}

fn exact_metric(key: &str) -> Value {
    json!({
        "key": key, "role": "quality", "kind": "binary", "label": "Acc",
        "grader_kind": "deterministic", "grader": {"check": "exact"}
    })
}

#[tokio::test]
async fn instrument_cases_metrics_and_expected_write_only() {
    let w = world().await;
    let inst = w
        .create_instrument(json!({
            "name": "website help",
            "purpose": "check answers",
            "subject_kind": "scripted",
            "model_ref": "m1"
        }))
        .await;
    let inst_id = id(&inst).to_owned();
    assert_eq!(inst["subject_kind"], json!("scripted"));
    assert_eq!(inst["status"], json!("draft"));
    let secret = "EXPECTED-KEY-9f3c-DO-NOT-ECHO";
    let case = w
        .create_case(
            &inst,
            json!({
                "input": {"message": "Where is my parcel?", "subject_output": "It is on the way."},
                "expected": secret,
                "tags": ["delivery", "shipping"],
                "source": "bdd"
            }),
        )
        .await;
    assert_eq!(case["expected_present"], json!(true));
    assert!(
        case.get("expected").is_none(),
        "the answer key is not part of the case view: {case}"
    );
    let (s, list) = w
        .read(&w.observer, &w.base(&format!("/{inst_id}/cases")))
        .await;
    assert_eq!(s, StatusCode::OK, "{list}");
    assert_eq!(list["items"].as_array().map(Vec::len), Some(1));
    assert!(
        !list.to_string().contains(secret),
        "the answer key leaked in the list: {list}"
    );
    let (s, got) = w.read(&w.observer, &w.base(&format!("/{inst_id}"))).await;
    assert_eq!(s, StatusCode::OK, "{got}");
    let (s, b) = w
        .call(
            &w.observer,
            "POST",
            &w.base(""),
            json!({"name": "x", "subject_kind": "scripted"}),
        )
        .await;
    assert_eq!(
        (s, b["error"]["missing_role"].as_str()),
        (StatusCode::FORBIDDEN, Some("job_designer")),
        "{b}"
    );
    let m = w.create_metric(&inst, exact_metric("answer_exact")).await;
    assert_eq!(m["key"], json!("answer_exact"));
    let (s, b) = w
        .call(
            &w.designer,
            "POST",
            &w.base(&format!("/{inst_id}/metrics")),
            json!({
                "key": "quality_rubric", "role": "quality", "kind": "judge", "label": "Rubric",
                "grader_kind": "rubric", "grader": {"model": "judge-1"}
            }),
        )
        .await;
    assert_eq!(
        (s, code(&b)),
        (StatusCode::UNPROCESSABLE_ENTITY, "rubric_required"),
        "{b}"
    );
    let case_id = id(&case).to_owned();
    let (s, b) = w
        .call(
            &w.designer,
            "PATCH",
            &w.base(&format!("/{inst_id}/cases/{case_id}")),
            json!({"tags": ["delivery"]}),
        )
        .await;
    assert_eq!(s, StatusCode::OK, "{b}");
    assert_eq!(b["tags"], json!(["delivery"]));
    assert!(!b.to_string().contains(secret));
    let (s, b) = w
        .call(
            &w.designer,
            "POST",
            &w.base(&format!("/{inst_id}/cases/import")),
            json!({"cases": [
                {"input": {"message": "q2"}, "expected": "a2"},
                {"input": {"message": "q3"}, "expected": "a3"}
            ]}),
        )
        .await;
    assert_eq!(s, StatusCode::CREATED, "{b}");
    assert_eq!(b["imported"], json!(2));
    assert_eq!(w.cases(&inst).await.len(), 3);
    let (s, _) = w
        .call(
            &w.designer,
            "DELETE",
            &w.base(&format!("/{inst_id}/cases/{case_id}")),
            Value::Null,
        )
        .await;
    assert_eq!(s, StatusCode::NO_CONTENT);
    let (s, _) = w
        .call(
            &w.designer,
            "DELETE",
            &w.base(&format!("/{inst_id}/metrics/answer_exact")),
            Value::Null,
        )
        .await;
    assert_eq!(s, StatusCode::NO_CONTENT);
}

#[tokio::test]
async fn split_is_deterministic_stratified_locked_and_freezes_cases() {
    let w = world().await;
    let inst = w
        .create_instrument(json!({"name": "split inst", "subject_kind": "scripted"}))
        .await;
    let a = w
        .create_case(
            &inst,
            json!({"input": {"message": "a"}, "expected": "a", "tags": ["alpha"]}),
        )
        .await;
    let b = w
        .create_case(
            &inst,
            json!({"input": {"message": "b"}, "expected": "b", "tags": ["alpha"]}),
        )
        .await;
    let c = w
        .create_case(
            &inst,
            json!({"input": {"message": "c"}, "expected": "c", "tags": ["beta"]}),
        )
        .await;
    let d = w
        .create_case(
            &inst,
            json!({"input": {"message": "d"}, "expected": "d", "tags": ["alpha"]}),
        )
        .await;
    let draw = w.draw_split(&inst, "split-seed-1").await;
    let ids: Vec<Uuid> = [&a, &b, &c, &d]
        .iter()
        .map(|v| Uuid::parse_str(id(v)).unwrap())
        .collect();
    let alpha = vec!["alpha".to_owned()];
    let beta = vec!["beta".to_owned()];
    let split_cases = vec![
        SplitCase {
            id: ids[0],
            tags: &alpha,
        },
        SplitCase {
            id: ids[1],
            tags: &alpha,
        },
        SplitCase {
            id: ids[2],
            tags: &beta,
        },
        SplitCase {
            id: ids[3],
            tags: &alpha,
        },
    ];
    let expected = draw_split(&split_cases, 0.5, b"split-seed-1").expect("draw");
    assert_eq!(draw["split_sha256"], json!(expected.split_sha256));
    let train_total: usize = expected.per_tag.iter().map(|t| t.train).sum();
    let test_total: usize = expected.per_tag.iter().map(|t| t.test).sum();
    assert_eq!(draw["train"], json!(train_total));
    assert_eq!(draw["test"], json!(test_total));
    let alpha_counts = expected.per_tag.iter().find(|t| t.tag == "alpha").unwrap();
    assert_eq!(
        (alpha_counts.total, alpha_counts.train, alpha_counts.test),
        (3, 2, 1)
    );
    let beta_counts = expected.per_tag.iter().find(|t| t.tag == "beta").unwrap();
    assert_eq!(
        (beta_counts.total, beta_counts.train, beta_counts.test),
        (1, 1, 0)
    );
    for item in w.cases(&inst).await {
        let case_id = Uuid::parse_str(item["id"].as_str().unwrap()).unwrap();
        let side = expected
            .per_case
            .iter()
            .find(|(cid, _)| *cid == case_id)
            .unwrap()
            .1;
        assert_eq!(item["split"], json!(side.as_str()));
    }
    let uri = w.base(&format!("/{}/split", id(&inst)));
    let (s, b) = w
        .call(&w.designer, "POST", &uri, json!({"seed": "other"}))
        .await;
    assert_eq!((s, code(&b)), (StatusCode::CONFLICT, "split_locked"), "{b}");
    let uri = w.base(&format!("/{}/cases", id(&inst)));
    let (s, b) = w
        .call(
            &w.designer,
            "POST",
            &uri,
            json!({"input": {"message": "late"}}),
        )
        .await;
    assert_eq!((s, code(&b)), (StatusCode::CONFLICT, "split_locked"), "{b}");
    let (s, b) = w
        .call(
            &w.designer,
            "PATCH",
            &w.base(&format!("/{}/cases/{}", id(&inst), id(&a))),
            json!({"input": {"message": "edited"}}),
        )
        .await;
    assert_eq!((s, code(&b)), (StatusCode::CONFLICT, "split_locked"), "{b}");
    let (s, b) = w
        .call(
            &w.designer,
            "DELETE",
            &w.base(&format!("/{}/cases/{}", id(&inst), id(&a))),
            Value::Null,
        )
        .await;
    assert_eq!((s, code(&b)), (StatusCode::CONFLICT, "split_locked"), "{b}");
}

#[tokio::test]
async fn signoff_human_only_digest_bound_and_readiness_names_every_gate() {
    let w = world().await;
    let inst = w
        .create_instrument(json!({
            "name": "signoff inst", "subject_kind": "scripted", "model_ref": "m1"
        }))
        .await;
    let inst_id = id(&inst).to_owned();
    w.create_case(
        &inst,
        json!({"input": {"message": "q", "subject_output": "a"}, "expected": "a"}),
    )
    .await;
    w.create_metric(&inst, exact_metric("acc")).await;
    let (s, b) = w.start_run(&inst, json!({})).await;
    assert_eq!((s, code(&b)), (StatusCode::CONFLICT, "no_version"), "{b}");
    w.draw_split(&inst, "s").await;
    let v = w.create_version(&inst, json!({})).await;
    let digest = v["digest"].as_str().unwrap().to_owned();
    let (s, b) = w.start_run(&inst, json!({})).await;
    assert_eq!(
        (s, code(&b)),
        (StatusCode::CONFLICT, "eval_not_ready"),
        "{b}"
    );
    assert_eq!(
        b["error"]["missing"],
        json!(["eval_grading", "eval_inputs"]),
        "every missing gate is named: {b}"
    );
    let so = w.request_signoff(&inst, "eval_inputs").await;
    assert_eq!(so["status"], json!("pending"));
    assert_eq!(so["artifact_sha256"], json!(digest));
    let sid = id(&so).to_owned();
    let uri = w.base(&format!("/{inst_id}/signoffs"));
    let (s, b) = w
        .call(&w.designer, "POST", &uri, json!({"gate": "eval_inputs"}))
        .await;
    assert_eq!((s, code(&b)), (StatusCode::CONFLICT, "gate_pending"), "{b}");
    // a job_designer cannot decide (only tenant_admin)
    let (s, b) = w.decide(&inst, &sid, &w.designer, "approve").await;
    assert_eq!(
        (s, b["error"]["missing_role"].as_str()),
        (StatusCode::FORBIDDEN, Some("tenant_admin")),
        "{b}"
    );
    // a service-account token never resolves a TenantCtx, so it can never decide a sign-off
    let service_tok = common::service(
        "agent-signup-intake",
        &["agent-signup-intake"],
        &["agent-signup-decide"],
    );
    let (s, b) = w.decide(&inst, &sid, &service_tok, "approve").await;
    assert!(
        s == StatusCode::UNAUTHORIZED || s == StatusCode::FORBIDDEN,
        "a service token decided a sign-off: {s} {b}"
    );
    let still: String = sqlx::query_scalar("SELECT status FROM eval_signoff WHERE id = $1")
        .bind(Uuid::parse_str(&sid).unwrap())
        .fetch_one(&w.e.owner)
        .await
        .unwrap();
    assert_eq!(still, "pending", "a refused decide writes nothing");
    let row = w.approve(&inst, &so["id"]).await;
    assert_eq!(row["status"], json!("approved"));
    assert!(
        row["decided_by"]
            .as_str()
            .is_some_and(|s| s.starts_with("u-admin")),
        "{row}"
    );
    // editing a metric after a sign-off was requested voids it
    let grading = w.request_signoff(&inst, "eval_grading").await;
    let (s, b) = w
        .call(
            &w.designer,
            "PATCH",
            &w.base(&format!("/{inst_id}/metrics/acc")),
            json!({"label": "Accuracy"}),
        )
        .await;
    assert_eq!(s, StatusCode::OK, "{b}");
    let grading_id = id(&grading).to_owned();
    let (s, b) = w.decide(&inst, &grading_id, &w.admin, "approve").await;
    assert_eq!((s, code(&b)), (StatusCode::CONFLICT, "signoff_void"), "{b}");
    let (s, b) = w.start_run(&inst, json!({})).await;
    assert_eq!(s, StatusCode::CONFLICT);
    assert_eq!(code(&b), "eval_not_ready");
    let missing = b["error"]["missing"]
        .as_array()
        .cloned()
        .unwrap_or_default();
    assert!(missing.contains(&json!("version")), "{b}");
    assert!(missing.contains(&json!("eval_inputs")), "{b}");
    // a fresh version, the old pending gate rejected, fresh sign-offs, and the run starts
    let v2 = w.create_version(&inst, json!({})).await;
    assert_ne!(v2["digest"], json!(digest));
    let (s, b) = w.decide(&inst, &grading_id, &w.admin, "reject").await;
    assert_eq!(s, StatusCode::OK, "{b}");
    assert_eq!(b["status"], json!("rejected"));
    for gate in ["eval_inputs", "eval_grading"] {
        let so = w.request_signoff(&inst, gate).await;
        assert_eq!(so["artifact_sha256"], v2["digest"]);
        let row = w.approve(&inst, &so["id"]).await;
        assert_eq!(row["status"], json!("approved"));
    }
    let (s, run) = w.start_run(&inst, json!({})).await;
    assert_eq!(s, StatusCode::CREATED, "{run}");
    assert_eq!(run["status"], json!("complete"), "{run}");
}

#[tokio::test]
async fn run_start_is_resume_and_a_failed_attempt_never_fills_a_slot() {
    let w = world().await;
    let inst = w
        .create_instrument(json!({"name": "run inst", "subject_kind": "scripted"}))
        .await;
    w.create_metric(&inst, exact_metric("acc")).await;
    w.create_case(
        &inst,
        json!({
            "input": {"message": "flaky", "subject_output": "yes", "fail_attempts": 1},
            "expected": "yes",
            "tags": ["solo"]
        }),
    )
    .await;
    w.draw_split(&inst, "seed").await;
    w.create_version(&inst, json!({})).await;
    w.sign_off_ready(&inst).await;
    let (s, run) = w.start_run(&inst, json!({})).await;
    assert_eq!(s, StatusCode::CREATED, "{run}");
    assert_eq!(run["status"], json!("partial"), "{run}");
    let run_id = id(&run).to_owned();
    let detail = w.run_detail(&inst, &run_id).await;
    assert_eq!(detail["report"]["graded"], json!(0));
    assert_eq!(detail["report"]["metrics"][0]["mean"], Value::Null);
    assert_eq!(detail["report"]["errors"]["total"], json!(1));
    assert_eq!(detail["report"]["errors"]["by_class"]["harness"], json!(1));
    assert_eq!(detail["attempts"].as_array().map(Vec::len), Some(1));
    let (_, results) = w
        .read(
            &w.designer,
            &w.base(&format!("/{}/runs/{run_id}/results", id(&inst))),
        )
        .await;
    assert_eq!(
        results["items"].as_array().map(Vec::len),
        Some(0),
        "a failed attempt never writes a result slot: {results}"
    );
    let (s, run2) = w.start_run(&inst, json!({})).await;
    assert_eq!(s, StatusCode::OK, "{run2}");
    assert_eq!(
        run2["id"], run["id"],
        "start on an existing variant resumes it"
    );
    assert_eq!(run2["status"], json!("complete"), "{run2}");
    let detail = w.run_detail(&inst, &run_id).await;
    assert_eq!(detail["report"]["graded"], json!(1));
    assert_eq!(detail["report"]["metrics"][0]["mean"], json!(1.0));
    assert_eq!(
        detail["report"]["errors"]["total"],
        json!(1),
        "the failed attempt stays in the append-only log"
    );
    assert_eq!(detail["attempts"].as_array().map(Vec::len), Some(1));
    // a fresh variant on the same version starts its own attempt counter (attempt 1 fails again)
    let (s, run3) = w.start_run(&inst, json!({"variant": "v1"})).await;
    assert_eq!(s, StatusCode::CREATED, "{run3}");
    assert_eq!(run3["status"], json!("partial"), "{run3}");
    let detail3 = w.run_detail(&inst, id(&run3)).await;
    assert_eq!(detail3["report"]["errors"]["total"], json!(1));
    // a bad variant is refused
    let (s, b) = w.start_run(&inst, json!({"variant": "v01"})).await;
    assert_eq!(
        (s, code(&b)),
        (StatusCode::UNPROCESSABLE_ENTITY, "invalid_variant"),
        "{b}"
    );
}

#[tokio::test]
async fn report_math_and_the_held_out_wall() {
    let w = world().await;
    let inst = w
        .create_instrument(json!({"name": "wall inst", "subject_kind": "scripted"}))
        .await;
    w.create_metric(&inst, exact_metric("acc")).await;
    // one singleton stratum (always train) and a pair stratum (one train, one test)
    w.create_case(
        &inst,
        json!({"input": {"message": "solo", "subject_output": "yes"}, "expected": "yes", "tags": ["solo"]}),
    )
    .await;
    w.create_case(
        &inst,
        json!({"input": {"message": "p1", "subject_output": "yes"}, "expected": "yes", "tags": ["pair"]}),
    )
    .await;
    w.create_case(
        &inst,
        json!({"input": {"message": "p2", "subject_output": "no"}, "expected": "yes", "tags": ["pair"]}),
    )
    .await;
    w.draw_split(&inst, "seed").await;
    w.create_version(&inst, json!({})).await;
    w.sign_off_ready(&inst).await;
    let (s, run) = w.start_run(&inst, json!({})).await;
    assert_eq!(s, StatusCode::CREATED, "{run}");
    assert_eq!(run["status"], json!("complete"), "{run}");
    let run_id = id(&run).to_owned();
    let cases = w.cases(&inst).await;
    let test_case = cases
        .iter()
        .find(|c| c["split"] == json!("test"))
        .expect("a test case");
    let test_id = id(test_case).to_owned();
    let detail = w.run_detail(&inst, &run_id).await;
    let report = &detail["report"];
    // expected mean from the observed split and the known outputs
    let scored: Vec<f64> = cases
        .iter()
        .map(|c| {
            let output = c["input"]["subject_output"].as_str().unwrap_or("");
            if output == "yes" { 1.0 } else { 0.0 }
        })
        .collect();
    let mean = scored.iter().sum::<f64>() / scored.len() as f64;
    let got_mean = report["metrics"][0]["mean"].as_f64().expect("mean");
    assert!(
        (got_mean - mean).abs() < 1e-9,
        "mean {got_mean} vs {mean}: {report}"
    );
    assert_eq!(report["metrics"][0]["n"], json!(3));
    assert!(report["metrics"][0]["ci_low"].as_f64().unwrap() <= got_mean);
    assert!(report["metrics"][0]["ci_high"].as_f64().unwrap() >= got_mean);
    // one held-out case at 1 rep → noise floor 1/sqrt(1) = 1.0
    let floor = report["noise_floor"].as_f64().expect("floor");
    assert!((floor - 1.0).abs() < 1e-12, "floor {floor}: {report}");
    // per-tag breakdown carries both strata and per-split carries the test split
    assert_eq!(report["per_tag"].as_array().map(Vec::len), Some(2));
    let split_test = report["per_split"]
        .as_array()
        .unwrap()
        .iter()
        .find(|g| g["group"] == json!("test"))
        .expect("test group");
    assert_eq!(split_test["n"], json!(1));
    // the held-out wall: an observer sees no test-split result row or transcript
    let (s, obs_results) = w
        .read(
            &w.observer,
            &w.base(&format!("/{}/runs/{run_id}/results", id(&inst))),
        )
        .await;
    assert_eq!(s, StatusCode::OK, "{obs_results}");
    assert_eq!(obs_results["items"].as_array().map(Vec::len), Some(2));
    assert_eq!(obs_results["held_out_hidden"], json!(1));
    assert!(
        obs_results["items"]
            .as_array()
            .unwrap()
            .iter()
            .all(|r| r["case_id"] != json!(test_id)),
        "{obs_results}"
    );
    let (s, all_results) = w
        .read(
            &w.designer,
            &w.base(&format!("/{}/runs/{run_id}/results", id(&inst))),
        )
        .await;
    assert_eq!(s, StatusCode::OK, "{all_results}");
    assert_eq!(all_results["items"].as_array().map(Vec::len), Some(3));
    assert_eq!(all_results["held_out_hidden"], json!(0));
    let trace_uri = w.base(&format!(
        "/{}/runs/{run_id}/results/{test_id}/0/trace",
        id(&inst)
    ));
    let (s, b) = w.read(&w.observer, &trace_uri).await;
    assert_eq!(
        (s, b["error"]["missing_role"].as_str()),
        (StatusCode::FORBIDDEN, Some("job_designer")),
        "a non-approver cannot read a held-out transcript: {b}"
    );
    let (s, trace) = w.read(&w.designer, &trace_uri).await;
    assert_eq!(s, StatusCode::OK, "{trace}");
    assert!(trace["raw_output"].is_string(), "{trace}");
    assert_eq!(trace["turns"].as_array().map(Vec::len), Some(2));
    let solo_id = cases
        .iter()
        .find(|c| c["split"] == json!("train") && c["tags"] == json!(["solo"]))
        .map(|c| id(c).to_owned())
        .expect("the solo case");
    let train_trace_uri = w.base(&format!(
        "/{}/runs/{run_id}/results/{solo_id}/0/trace",
        id(&inst)
    ));
    let (s, _) = w.read(&w.observer, &train_trace_uri).await;
    assert_eq!(
        s,
        StatusCode::OK,
        "a train-split transcript is not held out"
    );
}

#[tokio::test]
async fn judge_must_not_be_the_subject_and_an_unconfigured_judge_is_a_grader_failure() {
    for (judge_model, needle) in [("subject-m1", "judge model"), ("judge-m2", "judge service")] {
        let w = world().await;
        let inst = w
            .create_instrument(json!({
                "name": format!("judge {judge_model}"),
                "subject_kind": "scripted",
                "model_ref": "subject-m1"
            }))
            .await;
        w.create_case(
            &inst,
            json!({"input": {"message": "q", "subject_output": "yes"}, "expected": "yes", "tags": ["solo"]}),
        )
        .await;
        w.create_metric(
            &inst,
            json!({
                "key": "q_rubric", "role": "quality", "kind": "judge", "label": "Rubric",
                "grader_kind": "rubric", "rubric": "Does the answer answer the question?",
                "grader": {"model": judge_model}
            }),
        )
        .await;
        w.draw_split(&inst, "s").await;
        w.create_version(&inst, json!({})).await;
        w.sign_off_ready(&inst).await;
        let (s, run) = w.start_run(&inst, json!({})).await;
        assert_eq!(s, StatusCode::CREATED, "{run}");
        assert_eq!(
            run["status"],
            json!("partial"),
            "a grader failure is never a scored slot: {run}"
        );
        let detail = w.run_detail(&inst, id(&run)).await;
        assert_eq!(
            detail["report"]["graded"],
            json!(0),
            "not a zero: no result row"
        );
        assert_eq!(detail["report"]["metrics"][0]["mean"], Value::Null);
        let attempt = &detail["attempts"][0];
        assert_eq!(attempt["failure_class"], json!("grader"), "{attempt}");
        assert!(
            attempt["message"].as_str().unwrap_or("").contains(needle),
            "{attempt}"
        );
    }
}

/// A rubric metric calls the judge service the metric names (`grader.judge_service`), stores the validated
/// `{score, explanation}` verdict as the grade, and meters the call as `eval_judge` under the run.
#[tokio::test]
async fn rubric_judge_calls_the_named_service_and_meters_the_call() {
    let w = world_with_keys().await;
    let (base, seen) = fake_chat_judge(
        200,
        vec![r#"{"score": 0.8, "explanation": "The answer states 30 days."}"#],
        "judge-m2",
    )
    .await;
    common::services::llm_small(&w.e, w.tenant, &base, "judge-m2", "judge-key").await;
    let inst = w
        .create_instrument(json!({
            "name": "rubric inst",
            "subject_kind": "scripted",
            "model_ref": "subject-m1"
        }))
        .await;
    w.create_case(
        &inst,
        json!({
            "input": {"message": "How long do I have to return?", "subject_output": "You have 30 days."},
            "expected": "30 days",
            "tags": ["solo"]
        }),
    )
    .await;
    w.create_metric(
        &inst,
        json!({
            "key": "quality_rubric", "role": "quality", "kind": "judge", "label": "Rubric",
            "grader_kind": "rubric",
            "rubric": "Does the answer state the return window?",
            "grader": {"model": "judge-m2", "judge_service": "llm_small"}
        }),
    )
    .await;
    w.draw_split(&inst, "s").await;
    w.create_version(&inst, json!({})).await;
    w.sign_off_ready(&inst).await;
    let (s, run) = w.start_run(&inst, json!({})).await;
    assert_eq!(s, StatusCode::CREATED, "{run}");
    assert_eq!(run["status"], json!("complete"), "{run}");
    let detail = w.run_detail(&inst, id(&run)).await;
    assert_eq!(detail["report"]["graded"], json!(1), "{detail}");
    assert_eq!(
        detail["report"]["metrics"][0]["mean"],
        json!(0.8),
        "{detail}"
    );
    let run_id = Uuid::parse_str(id(&run)).unwrap();
    let (judge_model, judge_usage, explanation): (Option<String>, Option<Value>, Value) =
        sqlx::query_as(
            "SELECT judge_model, judge_usage, explanation FROM eval_case_result WHERE run_id = $1",
        )
        .bind(run_id)
        .fetch_one(&w.e.owner)
        .await
        .unwrap();
    assert_eq!(judge_model.as_deref(), Some("judge-m2"));
    assert_eq!(judge_usage.unwrap()["tokens_in"], json!(12));
    assert_eq!(
        explanation["quality_rubric"]["explanation"],
        json!("The answer states 30 days."),
        "{explanation}"
    );
    let usage: (String, String, i64, i64) = sqlx::query_as(
        "SELECT source, \"use\", tokens_in, tokens_out FROM usage_event \
         WHERE eval_run_id = $1 AND source = 'eval'",
    )
    .bind(run_id)
    .fetch_one(&w.e.owner)
    .await
    .unwrap();
    assert_eq!(usage, ("eval".to_owned(), "eval_judge".to_owned(), 12, 5));
    let bodies = seen.lock().unwrap().clone();
    assert_eq!(bodies.len(), 1);
    assert_eq!(bodies[0]["model"], json!("judge-m2"));
    assert_eq!(bodies[0]["temperature"], json!(0));
    assert_eq!(bodies[0]["max_tokens"], json!(1024));
    assert!(
        bodies[0]["messages"][0]["content"]
            .as_str()
            .unwrap()
            .contains("grading one answer against a rubric"),
        "{:?}",
        bodies[0]
    );
    assert!(
        bodies[0]["messages"][1]["content"]
            .as_str()
            .unwrap()
            .contains("Does the answer state the return window?"),
        "{:?}",
        bodies[0]
    );
    // The answer key is not sent to a rubric judge (it grades against the rubric, not the gold).
    assert!(
        !bodies[0]["messages"][1]["content"]
            .as_str()
            .unwrap()
            .contains("\"30 days\""),
        "the rubric prompt carries input + rubric + candidate only: {:?}",
        bodies[0]
    );
}

/// An instrument of three scripted cases graded by one rubric judge on `service` (12 tokens in per call, priced at
/// 12 cents), ready to run. The first case fails its first `fail_attempts` attempts of every run.
async fn priced_judge_instrument(w: &W, service: &str, fail_attempts: u64) -> Value {
    let inst = w
        .create_instrument(json!({
            "name": format!("priced rubric {service}"),
            "subject_kind": "scripted",
            "model_ref": "subject-m1"
        }))
        .await;
    for (tag, fails) in [("solo", fail_attempts), ("pair", 0), ("pair", 0)] {
        w.create_case(
            &inst,
            json!({
                "input": {
                    "message": "q", "subject_output": "You have 30 days.", "fail_attempts": fails
                },
                "expected": "30 days",
                "tags": [tag]
            }),
        )
        .await;
    }
    w.create_metric(
        &inst,
        json!({
            "key": "quality_rubric", "role": "quality", "kind": "judge", "label": "Rubric",
            "grader_kind": "rubric",
            "rubric": "Does the answer state the return window?",
            "grader": {"model": "judge-m2", "judge_service": service}
        }),
    )
    .await;
    w.draw_split(&inst, "s").await;
    w.create_version(
        &inst,
        json!({"prices": {"judge-m2": {"in_cents_per_1k": 1000, "out_cents_per_1k": 0}}}),
    )
    .await;
    w.sign_off_ready(&inst).await;
    inst
}

/// The cost ceiling is enforced between slots: a fresh run stops once it has spent it, ends `partial` with the slot
/// it filled, refuses a plain resume, and finishes the other slots under a raised ceiling.
#[tokio::test]
async fn cost_ceiling_stops_a_run_between_slots_and_a_raised_one_resumes_it() {
    let w = world_with_keys().await;
    let (base, seen) = fake_chat_judge(
        200,
        vec![r#"{"score": 0.8, "explanation": "ok"}"#],
        "judge-m2",
    )
    .await;
    common::services::llm_small(&w.e, w.tenant, &base, "judge-m2", "judge-key").await;
    let inst = priced_judge_instrument(&w, "llm_small", 0).await;
    let (s, run) = w.start_run(&inst, json!({"cost_ceiling_cents": 1})).await;
    assert_eq!(s, StatusCode::CREATED, "{run}");
    assert_eq!(run["status"], json!("partial"), "{run}");
    let detail = w.run_detail(&inst, id(&run)).await;
    assert_eq!(detail["report"]["graded"], json!(1), "{detail}");
    assert_eq!(seen.lock().unwrap().len(), 1, "no call after the ceiling");

    let (s, b) = w.start_run(&inst, json!({})).await;
    assert_eq!(
        (s, code(&b)),
        (StatusCode::CONFLICT, "cost_ceiling_reached"),
        "{b}"
    );
    assert_eq!(seen.lock().unwrap().len(), 1);

    let (s, again) = w
        .start_run(&inst, json!({"cost_ceiling_cents": 1000}))
        .await;
    assert_eq!(s, StatusCode::OK, "{again}");
    assert_eq!(id(&again), id(&run));
    assert_eq!(again["status"], json!("complete"), "{again}");
    let detail = w.run_detail(&inst, id(&run)).await;
    assert_eq!(detail["report"]["graded"], json!(3), "{detail}");
    assert_eq!(seen.lock().unwrap().len(), 3, "a filled slot is not re-run");
    let raised: Vec<Value> = sqlx::query_scalar(
        "SELECT details FROM audit_event WHERE action = 'eval.run.start' \
         AND details ? 'previous_cost_ceiling_cents'",
    )
    .fetch_all(&w.e.owner)
    .await
    .unwrap();
    assert_eq!(raised.len(), 1, "{raised:?}");
    assert_eq!(raised[0]["cost_ceiling_cents"], json!(1000));
    assert_eq!(raised[0]["previous_cost_ceiling_cents"], json!(1));
}

/// Spawn one request against the router and collect `(status, JSON body)`.
fn spawn_call(
    app: axum::Router,
    req: axum::http::Request<axum::body::Body>,
) -> tokio::task::JoinHandle<(StatusCode, Value)> {
    tokio::spawn(async move { common::send(&app, req).await })
}

/// Raising a ceiling locks the run row before reading the previous value: a concurrent ceiling change committed
/// while the raise waits is the previous value the audit records.
#[tokio::test]
async fn a_ceiling_raise_records_the_previous_value_under_the_row_lock() {
    let w = world_with_keys().await;
    let (base, seen) = fake_chat_judge(
        200,
        vec![r#"{"score": 0.8, "explanation": "ok"}"#],
        "judge-m2",
    )
    .await;
    common::services::llm_small(&w.e, w.tenant, &base, "judge-m2", "judge-key").await;
    let inst = priced_judge_instrument(&w, "llm_small", 0).await;
    let (s, run) = w.start_run(&inst, json!({"cost_ceiling_cents": 1})).await;
    assert_eq!(s, StatusCode::CREATED, "{run}");
    assert_eq!(run["status"], json!("partial"), "{run}");
    assert_eq!(seen.lock().unwrap().len(), 1);
    let run_id = Uuid::parse_str(id(&run)).unwrap();

    // Hold the run row locked, start the raise, then change the ceiling and commit from the locking transaction.
    let mut conn = w.e.owner.acquire().await.unwrap();
    sqlx::query("BEGIN").execute(&mut *conn).await.unwrap();
    sqlx::query("SELECT 1 FROM eval_run WHERE id = $1 FOR UPDATE")
        .bind(run_id)
        .execute(&mut *conn)
        .await
        .unwrap();
    let inst_id = id(&inst).to_owned();
    let raise_request = || {
        common::json(
            "POST",
            &w.base(&format!("/{inst_id}/runs")),
            Some(&w.designer),
            json!({"cost_ceiling_cents": 1000}),
        )
    };
    let mut raise = Some(spawn_call(w.e.app.clone(), raise_request()));
    // The shared CI runner is slow (the suite has taken 40 minutes; issue #309) and the test server can briefly
    // refuse a connection (#311): wait generously for the lock waiter and retry a request that answered 503
    // `unavailable` from pool saturation instead of treating it as the answer to the lock test.
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(60);
    let mut waited = false;
    loop {
        let waiting: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM pg_stat_activity WHERE datname = current_database() \
             AND pid <> pg_backend_pid() AND wait_event_type = 'Lock' AND query ILIKE '%eval_run%'",
        )
        .fetch_one(&mut *conn)
        .await
        .unwrap();
        if waiting > 0 {
            waited = true;
            break;
        }
        if raise.as_ref().is_some_and(|h| h.is_finished()) {
            let (s, b) = raise.take().unwrap().await.expect("raise request");
            assert_eq!(
                s,
                StatusCode::SERVICE_UNAVAILABLE,
                "the ceiling raise finished before blocking on the held run row lock: {s} {b}"
            );
            assert!(
                tokio::time::Instant::now() < deadline,
                "the ceiling raise never blocked on the held run row lock (503 unavailable until the deadline)"
            );
            raise = Some(spawn_call(w.e.app.clone(), raise_request()));
            tokio::time::sleep(std::time::Duration::from_millis(100)).await;
            continue;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "the ceiling raise did not block on the held run row lock within 60s"
        );
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
    let raise = raise.take().expect("a raise request is pending");
    sqlx::query("UPDATE eval_run SET cost_ceiling_cents = 50 WHERE id = $1")
        .bind(run_id)
        .execute(&mut *conn)
        .await
        .unwrap();
    sqlx::query("COMMIT").execute(&mut *conn).await.unwrap();
    drop(conn);

    let (s, raised) = raise.await.expect("raise request");
    assert_eq!(s, StatusCode::OK, "{raised}");
    assert_eq!(raised["status"], json!("complete"), "{raised}");
    let details: Vec<Value> = sqlx::query_scalar(
        "SELECT details FROM audit_event WHERE action = 'eval.run.start' \
         AND details ? 'previous_cost_ceiling_cents'",
    )
    .fetch_all(&w.e.owner)
    .await
    .unwrap();
    assert_eq!(details.len(), 1, "{details:?}");
    assert_eq!(details[0]["cost_ceiling_cents"], json!(1000));
    assert_eq!(
        details[0]["previous_cost_ceiling_cents"],
        json!(50),
        "the previous value is read after the row lock: {details:?}"
    );
}

/// A zero cents ceiling cannot admit any slot, so it is refused before a run row is created.
#[tokio::test]
async fn a_zero_cost_ceiling_is_refused_at_start() {
    let w = world_with_keys().await;
    let (base, _seen) = fake_chat_judge(
        200,
        vec![r#"{"score": 0.8, "explanation": "ok"}"#],
        "judge-m2",
    )
    .await;
    common::services::llm_small(&w.e, w.tenant, &base, "judge-m2", "judge-key").await;
    let inst = priced_judge_instrument(&w, "llm_small", 0).await;
    let inst_id = Uuid::parse_str(id(&inst)).unwrap();
    let (s, b) = w.start_run(&inst, json!({"cost_ceiling_cents": 0})).await;
    assert_eq!(
        (s, code(&b)),
        (StatusCode::UNPROCESSABLE_ENTITY, "invalid_cost_ceiling"),
        "{b}"
    );
    let runs: i64 = sqlx::query_scalar("SELECT count(*) FROM eval_run WHERE instrument_id = $1")
        .bind(inst_id)
        .fetch_one(&w.e.owner)
        .await
        .unwrap();
    assert_eq!(runs, 0, "no queued run was left behind");
}

/// A round that is `partial` because a slot failed, with its spend past the ceiling but every slot attempted, was not
/// stopped by the ceiling and is settled on its numbers.
#[tokio::test]
async fn a_failed_slot_past_the_ceiling_is_not_a_ceiling_stop() {
    let w = world_with_keys().await;
    let (base, seen) = fake_chat_judge(
        200,
        vec![r#"{"score": 0.8, "explanation": "ok"}"#],
        "judge-m2",
    )
    .await;
    common::services::llm_small(&w.e, w.tenant, &base, "judge-m2", "judge-key").await;
    let inst = priced_judge_instrument(&w, "llm_small", 1).await;
    // the first case fails its first attempt: the second start completes the baseline
    let (_, run) = w.start_run(&inst, json!({})).await;
    assert_eq!(run["status"], json!("partial"), "{run}");
    let (_, run) = w.start_run(&inst, json!({})).await;
    assert_eq!(run["status"], json!("complete"), "{run}");
    let (s, climb) = w
        .call(
            &w.designer,
            "POST",
            &w.base(&format!("/{}/climbs", id(&inst))),
            json!({
                "goal": {"target": "quality_rubric", "direction": "higher"},
                "stopping": "manual", "delta": 1.0, "reps": 1,
                "approve_each_round": false, "cost_ceiling_cents": 20
            }),
        )
        .await;
    assert_eq!(s, StatusCode::CREATED, "{climb}");
    w.approve(&inst, &climb["plan_signoff_id"]).await;
    // failed, 12 cents, 24 cents: the ceiling of 20 is passed by the last slot
    let (s, r1) = w
        .call(
            &w.designer,
            "POST",
            &w.base(&format!("/{}/climbs/{}/round", id(&inst), id(&climb))),
            json!({
                "prediction": {
                    "metric": "quality_rubric", "direction": "higher", "interval": [0.5, 1.0],
                    "falsifier": "held-out delta below 1.0"
                },
                "change_md": "a round"
            }),
        )
        .await;
    assert_eq!(s, StatusCode::CREATED, "{r1}");
    assert_eq!(seen.lock().unwrap().len(), 5, "no slot was skipped");
    assert_eq!(r1["status"], json!("partial"), "{r1}");
    assert_eq!(r1["reason"], json!("no_change"), "{r1}");
}

/// A judge call is metered like every other model call: its ledger row carries the licence and, with emit on, an
/// `llm_small` call has one outbox row. `decision_model` and `gate_judge` calls are billed by license-authz and the
/// router, so they have none; they still count toward the run's cost.
#[tokio::test]
async fn judge_calls_reach_the_metering_outbox_with_the_licence() {
    let metering_url = crate::redis_env::url().await;
    let e = common::env_with(|v| {
        common::services::with_keys(v);
        v.insert("METERING_EMIT_ENABLED".into(), "true".into());
        v.insert("METERING_REDIS_URL".into(), metering_url.clone());
    })
    .await;
    let w = world_on(e).await;
    sqlx::query("UPDATE tenants SET licence_id = 'lic-eval' WHERE id = $1")
        .bind(w.tenant)
        .execute(&w.e.owner)
        .await
        .unwrap();
    let (base, _seen) = fake_chat_judge(
        200,
        vec![r#"{"score": 0.8, "explanation": "ok"}"#],
        "judge-m2",
    )
    .await;
    common::services::llm_small(&w.e, w.tenant, &base, "judge-m2", "judge-key").await;
    let inst = priced_judge_instrument(&w, "llm_small", 0).await;
    let (s, run) = w.start_run(&inst, json!({})).await;
    assert_eq!(s, StatusCode::CREATED, "{run}");
    assert_eq!(run["status"], json!("complete"), "{run}");
    let run_id = Uuid::parse_str(id(&run)).unwrap();
    // one ledger row and one outbox row per judge call, joined on the event key
    let billed: Vec<(String, Option<String>, Option<String>)> = sqlx::query_as(
        "SELECT u.\"use\", u.license_id, o.fields ->> 'license_id' FROM usage_event u \
         LEFT JOIN metering_outbox o ON o.tenant_id = u.tenant_id AND o.event_key = u.event_key \
         WHERE u.tenant_id = $1 AND u.eval_run_id = $2",
    )
    .bind(w.tenant)
    .bind(run_id)
    .fetch_all(&w.e.owner)
    .await
    .unwrap();
    let lic = Some("lic-eval".to_owned());
    assert_eq!(billed, vec![("eval_judge".to_owned(), lic.clone(), lic); 3]);
    let outbox: i64 =
        sqlx::query_scalar("SELECT count(*) FROM metering_outbox WHERE tenant_id = $1")
            .bind(w.tenant)
            .fetch_one(&w.e.owner)
            .await
            .unwrap();
    assert_eq!(outbox, 3);

    for service in ["decision_model", "gate_judge"] {
        common::services::put(
            &w.e,
            w.tenant,
            service,
            Some("inference-router"),
            "openai_chat",
            &base,
            "judge-m2",
            "judge-key",
        )
        .await;
        let inst = priced_judge_instrument(&w, service, 0).await;
        let (s, run) = w.start_run(&inst, json!({})).await;
        assert_eq!(s, StatusCode::CREATED, "{service}: {run}");
        assert_eq!(run["status"], json!("complete"), "{service}: {run}");
        let detail = w.run_detail(&inst, id(&run)).await;
        assert_eq!(
            detail["report"]["cost"]["judge"],
            json!(36.0),
            "{service}: {detail}"
        );
        let (rows, billed): (i64, i64) = sqlx::query_as(
            "SELECT count(*), count(o.event_key) FROM usage_event u \
             LEFT JOIN metering_outbox o ON o.tenant_id = u.tenant_id AND o.event_key = u.event_key \
             WHERE u.eval_run_id = $1 AND u.\"use\" = 'eval_judge'",
        )
        .bind(Uuid::parse_str(id(&run)).unwrap())
        .fetch_one(&w.e.owner)
        .await
        .unwrap();
        assert_eq!((rows, billed), (3, 0), "{service}");
    }
}

/// A pairwise metric sends the answer key as reference A and the subject's answer as candidate B; its verdict is
/// the score. A malformed judge verdict is a `grader` attempt failure after at most one corrective retry — never
/// a zero and never a slot.
#[tokio::test]
async fn pairwise_judge_uses_the_answer_key_as_reference_and_a_malformed_verdict_never_scores() {
    // pairwise: reference A = expected, candidate B = output
    let w = world_with_keys().await;
    let (base, seen) = fake_chat_judge(
        200,
        vec![r#"{"score": 0.6, "explanation": "Partly matches the reference."}"#],
        "pair-m2",
    )
    .await;
    common::services::llm_small(&w.e, w.tenant, &base, "pair-m2", "pair-key").await;
    let inst = w
        .create_instrument(json!({
            "name": "pairwise inst",
            "subject_kind": "scripted",
            "model_ref": "subject-m1"
        }))
        .await;
    w.create_case(
        &inst,
        json!({
            "input": {"message": "How long do I have to return?", "subject_output": "Thirty days, I think."},
            "expected": "You have 30 days to return.",
            "tags": ["solo"]
        }),
    )
    .await;
    w.create_metric(
        &inst,
        json!({
            "key": "pairwise_win", "role": "quality", "kind": "judge", "label": "Pairwise",
            "grader_kind": "pairwise",
            "rubric": "Which answer would the customer rather receive?",
            "grader": {"model": "pair-m2", "judge_service": "llm_small"}
        }),
    )
    .await;
    w.draw_split(&inst, "s").await;
    w.create_version(&inst, json!({})).await;
    w.sign_off_ready(&inst).await;
    let (s, run) = w.start_run(&inst, json!({})).await;
    assert_eq!(s, StatusCode::CREATED, "{run}");
    assert_eq!(run["status"], json!("complete"), "{run}");
    let detail = w.run_detail(&inst, id(&run)).await;
    assert_eq!(
        detail["report"]["metrics"][0]["mean"],
        json!(0.6),
        "{detail}"
    );
    let bodies = seen.lock().unwrap().clone();
    assert_eq!(bodies.len(), 1);
    assert!(
        bodies[0]["messages"][0]["content"]
            .as_str()
            .unwrap()
            .contains("comparing two answers"),
        "{:?}",
        bodies[0]
    );
    let user: Value =
        serde_json::from_str(bodies[0]["messages"][1]["content"].as_str().unwrap()).unwrap();
    assert_eq!(user["reference_a"], json!("You have 30 days to return."));
    assert_eq!(user["candidate_b"], json!("Thirty days, I think."));
    assert_eq!(
        user["rubric"],
        json!("Which answer would the customer rather receive?")
    );

    // malformed verdict: one corrective retry, then a grader attempt failure and no slot
    let w = world_with_keys().await;
    let (base, seen) = fake_chat_judge(200, vec!["I think it is about 0.8 maybe"], "bad-m2").await;
    common::services::llm_small(&w.e, w.tenant, &base, "bad-m2", "bad-key").await;
    let inst = w
        .create_instrument(json!({
            "name": "bad judge inst",
            "subject_kind": "scripted",
            "model_ref": "subject-m1"
        }))
        .await;
    w.create_case(
        &inst,
        json!({"input": {"message": "q", "subject_output": "yes"}, "expected": "yes", "tags": ["solo"]}),
    )
    .await;
    w.create_metric(
        &inst,
        json!({
            "key": "q_rubric", "role": "quality", "kind": "judge", "label": "Rubric",
            "grader_kind": "rubric", "rubric": "Does the answer answer the question?",
            "grader": {"model": "bad-m2", "judge_service": "llm_small"}
        }),
    )
    .await;
    w.draw_split(&inst, "s").await;
    w.create_version(&inst, json!({})).await;
    w.sign_off_ready(&inst).await;
    let (s, run) = w.start_run(&inst, json!({})).await;
    assert_eq!(s, StatusCode::CREATED, "{run}");
    assert_eq!(run["status"], json!("partial"), "{run}");
    let detail = w.run_detail(&inst, id(&run)).await;
    assert_eq!(detail["report"]["graded"], json!(0), "{detail}");
    assert_eq!(detail["report"]["metrics"][0]["mean"], Value::Null);
    let attempt = &detail["attempts"][0];
    assert_eq!(attempt["failure_class"], json!("grader"), "{attempt}");
    assert!(
        attempt["message"]
            .as_str()
            .unwrap_or("")
            .contains("malformed"),
        "{attempt}"
    );
    let bodies = seen.lock().unwrap().clone();
    assert_eq!(
        bodies.len(),
        2,
        "one corrective retry, then a grader attempt failure: {bodies:?}"
    );
    assert_eq!(
        bodies[1]["messages"].as_array().map(Vec::len),
        Some(4),
        "the retry carries the corrective turn: {:?}",
        bodies[1]
    );
}

/// A fake `POST /v1/systemone` Laya: noul answers `p_true`, choice its first criterion at confidence 0.85, score
/// level 3 at confidence 0.8 (the b5 fake's shape).
async fn fake_laya(p_true: f64) -> String {
    use axum::extract::State as AxState;
    use axum::routing::post;
    use axum::{Json, Router};
    let app = Router::new()
        .route(
            "/v1/systemone",
            post(
                |AxState(p): AxState<f64>, Json(body): Json<Value>| async move {
                    let mut answers = serde_json::Map::new();
                    if let Some(qs) = body["questions"].as_object() {
                        for (qid, q) in qs {
                            let a = match q["type"].as_str().unwrap_or("noul") {
                                "choice" => {
                                    let keys: Vec<String> = q["criteria"]
                                        .as_object()
                                        .map(|m| m.keys().cloned().collect())
                                        .unwrap_or_default();
                                    let top = keys.first().cloned().unwrap_or_default();
                                    let mut probs = serde_json::Map::new();
                                    for k in &keys {
                                        probs.insert(
                                            k.clone(),
                                            json!(if *k == top { 0.9 } else { 0.05 }),
                                        );
                                    }
                                    json!({"type": "choice", "choice": top, "probabilities": probs,
                                           "confidence": 0.85})
                                }
                                "score" => {
                                    let n = q["criteria"].as_array().map_or(1, Vec::len);
                                    let top = 3.min(n.saturating_sub(1));
                                    let probs: serde_json::Map<String, Value> = (0..n)
                                        .map(|i| {
                                            (
                                                i.to_string(),
                                                json!(if i == top { 0.8 } else { 0.05 }),
                                            )
                                        })
                                        .collect();
                                    json!({"type": "score", "score": top, "legend": {},
                                           "probabilities": probs, "confidence": 0.8})
                                }
                                _ => json!({"type": "noul", "noul": p}),
                            };
                            answers.insert(qid.clone(), a);
                        }
                    }
                    Json(json!({
                        "model": "laya-jev-test",
                        "answers": answers,
                        "usage": {"input_tokens": 7, "output_tokens": 2}
                    }))
                },
            ),
        )
        .with_state(p_true);
    let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", l.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(l, app).await.unwrap() });
    base
}

/// A fake `gate_judge` (OpenAI chat): every asked P1 judge key answers `true` when the state message names
/// `handover`, else `false`.
async fn fake_gate_judge() -> (String, std::sync::Arc<std::sync::Mutex<Vec<Value>>>) {
    use axum::extract::State as AxState;
    use axum::routing::post;
    use axum::{Json, Router};
    type Seen = std::sync::Arc<std::sync::Mutex<Vec<Value>>>;
    let seen: Seen = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
    let app = Router::new()
        .route(
            "/v1/chat/completions",
            post(
                |AxState(seen): AxState<Seen>, Json(body): Json<Value>| async move {
                    seen.lock().unwrap().push(body.clone());
                    let content = body["messages"][1]["content"].as_str().unwrap_or("{}");
                    let parsed: Value = serde_json::from_str(content).unwrap_or(Value::Null);
                    let message = parsed["state"]["message"].as_str().unwrap_or("");
                    let fire = message.contains("handover");
                    let mut out = serde_json::Map::new();
                    if let Some(qs) = parsed["questions"].as_object() {
                        for k in qs.keys() {
                            out.insert(k.clone(), json!({"noul": fire}));
                        }
                    }
                    let answers =
                        serde_json::to_string(&json!({"answers": out})).unwrap_or_default();
                    Json(json!({
                        "model": "local-llm",
                        "choices": [{"message": {"role": "assistant", "content": answers}}],
                        "usage": {"prompt_tokens": 11, "completion_tokens": 3}
                    }))
                },
            ),
        )
        .with_state(seen.clone());
    let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", l.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(l, app).await.unwrap() });
    (base, seen)
}

/// A world on the B5 test job whose P1 gate asks a fake Laya and a fake `gate_judge` (the judge's calls are seen).
async fn gate_point_world() -> (W, Uuid, std::sync::Arc<std::sync::Mutex<Vec<Value>>>) {
    let e = common::env_with(common::services::with_keys).await;
    let tenant = Uuid::new_v4();
    let f = crate::b5::support::new_job_for(&e, tenant).await;
    let job_key = f.job.job_key.clone();
    let designer_sub = format!("u-designer-{}", tenant.simple());
    insert_user(&e.owner, &designer_sub, tenant, "job_designer").await;
    let admin_sub = format!("u-admin-{}", tenant.simple());
    insert_user(&e.owner, &admin_sub, tenant, "tenant_admin").await;
    let w = W {
        e,
        tenant,
        designer: person(&designer_sub, &[]),
        admin: person(&admin_sub, &[]),
        observer: person(&designer_sub, &[]),
        job: job_key,
    };
    // the B5 test template's safety choice gate always hands over at confidence 0.85; turn it off so the allow
    // case is decided by the judge key alone
    sqlx::query(
        "INSERT INTO job_gate_question_setting (tenant_id, job_id, gate, enabled, updated_by) \
         VALUES ($1, $2, 'BS', false, 'test') \
         ON CONFLICT (tenant_id, job_id, gate) DO UPDATE SET enabled = false, \
            updated_at = clock_timestamp()",
    )
    .bind(tenant)
    .bind(f.job.job_id)
    .execute(&w.e.owner)
    .await
    .unwrap();
    let laya = fake_laya(0.06).await;
    let (judge_base, judge_seen) = fake_gate_judge().await;
    common::services::decision_model(&w.e, tenant, &laya, "jev-test", "laya-key").await;
    common::services::gate_judge(&w.e, tenant, &judge_base, "local-llm", "judge-key").await;
    (w, f.job.job_id, judge_seen)
}

/// A `gate_point` case replays the gate engine over the job's draft design questions — a fake Laya for the
/// decision-model questions and a fake `gate_judge` for the platform P1 judge keys — and stores the decision as
/// the output the `gate_verdict` grader reads. The replay writes no gate log.
#[tokio::test]
async fn gate_point_subject_replays_the_gate_engine_over_the_design() {
    let (w, job_id, judge_seen) = gate_point_world().await;
    let inst = w
        .create_instrument(json!({
            "name": "p1 gate point",
            "subject_kind": "gate_point",
            "entry_point": "P1",
            "model_ref": "jev-test"
        }))
        .await;
    w.create_case(
        &inst,
        json!({
            "input": {"point": "P1", "message": "Where is my order?", "target_gate": "B1"},
            "expected": {"decision": "allow"},
            "tags": ["p1"]
        }),
    )
    .await;
    w.create_case(
        &inst,
        json!({
            "input": {"point": "P1", "message": "please handover me now", "target_gate": "B1"},
            "expected": {"decision": "handover"},
            "tags": ["p1"]
        }),
    )
    .await;
    w.create_metric(
        &inst,
        json!({
            "key": "gate_decision", "role": "quality", "kind": "binary", "label": "Gate decision",
            "grader_kind": "deterministic",
            "grader": {"check": "gate_verdict", "gate": "B1"}
        }),
    )
    .await;
    w.draw_split(&inst, "s").await;
    w.create_version(&inst, json!({})).await;
    w.sign_off_ready(&inst).await;
    let (s, run) = w.start_run(&inst, json!({})).await;
    assert_eq!(s, StatusCode::CREATED, "{run}");
    assert_eq!(run["status"], json!("complete"), "{run}");
    let detail = w.run_detail(&inst, id(&run)).await;
    assert_eq!(detail["report"]["graded"], json!(2), "{detail}");
    assert_eq!(
        detail["report"]["metrics"][0]["mean"],
        json!(1.0),
        "{detail}"
    );
    let run_id = Uuid::parse_str(id(&run)).unwrap();
    let rows: Vec<(Value, String)> = sqlx::query_as(
        "SELECT r.grade, t.raw_output FROM eval_case_result r \
         JOIN eval_trace t ON t.run_id = r.run_id AND t.case_id = r.case_id AND t.rep = r.rep \
         WHERE r.run_id = $1 ORDER BY r.case_id, r.rep",
    )
    .bind(run_id)
    .fetch_all(&w.e.owner)
    .await
    .unwrap();
    assert_eq!(rows.len(), 2);
    let mut decisions = Vec::new();
    for (grade, raw) in &rows {
        assert_eq!(grade["gate_decision"], json!(1.0), "{grade}");
        let out: Value = serde_json::from_str(raw).unwrap();
        assert_eq!(out["gate"], json!("B1"), "{out}");
        assert_eq!(out["called"], json!(true), "{out}");
        decisions.push(out["decision"].as_str().unwrap_or("").to_owned());
    }
    decisions.sort();
    assert_eq!(decisions, ["allow", "handover"], "{decisions:?}");
    assert!(
        !judge_seen.lock().unwrap().is_empty(),
        "the fake gate_judge was asked"
    );
    let logs: i64 = sqlx::query_scalar("SELECT count(*) FROM gate_evaluation WHERE job_id = $1")
        .bind(job_id)
        .fetch_one(&w.e.owner)
        .await
        .unwrap();
    assert_eq!(logs, 0, "a gate_point eval replay writes no gate log");
}

/// The gate engine's calls for a `gate_point` slot are the run's spend: the rows name the run, so the run ceiling
/// stops it between slots, a round its ceiling stopped is never kept, and the climb ceiling admits no next round.
#[tokio::test]
async fn gate_point_spend_counts_toward_the_run_and_climb_ceilings() {
    let (w, job_id, judge_seen) = gate_point_world().await;
    let inst = w
        .create_instrument(json!({
            "name": "p1 spend",
            "subject_kind": "gate_point",
            "entry_point": "P1",
            "model_ref": "jev-test"
        }))
        .await;
    for (message, tag) in [("one", "solo"), ("two", "pair"), ("three", "pair")] {
        w.create_case(
            &inst,
            json!({
                "input": {"point": "P1", "message": message, "target_gate": "B1"},
                "expected": {"decision": "handover"},
                "tags": [tag]
            }),
        )
        .await;
    }
    w.create_metric(
        &inst,
        json!({
            "key": "gate_decision", "role": "quality", "kind": "binary", "label": "Gate decision",
            "grader_kind": "deterministic",
            "grader": {"check": "gate_verdict", "gate": "B1"}
        }),
    )
    .await;
    w.draw_split(&inst, "seed").await;
    // one judge call is 11 tokens in: 11 cents
    w.create_version(
        &inst,
        json!({"prices": {"local-llm": {"in_cents_per_1k": 1000, "out_cents_per_1k": 0}}}),
    )
    .await;
    w.sign_off_ready(&inst).await;

    let (s, run) = w.start_run(&inst, json!({"cost_ceiling_cents": 1})).await;
    assert_eq!(s, StatusCode::CREATED, "{run}");
    assert_eq!(run["status"], json!("partial"), "{run}");
    assert_eq!(judge_seen.lock().unwrap().len(), 1, "one slot ran");
    let run_id = Uuid::parse_str(id(&run)).unwrap();
    let rows: Vec<(String, String, Option<Uuid>, i64)> = sqlx::query_as(
        "SELECT source, \"use\", eval_run_id, tokens_in FROM usage_event \
         WHERE job_id = $1 AND model = 'local-llm'",
    )
    .bind(job_id)
    .fetch_all(&w.e.owner)
    .await
    .unwrap();
    assert_eq!(
        rows,
        vec![(
            "eval".to_owned(),
            "eval_subject".to_owned(),
            Some(run_id),
            11
        )]
    );
    let gate_rows: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM usage_event WHERE job_id = $1 AND source = 'gate'",
    )
    .bind(job_id)
    .fetch_one(&w.e.owner)
    .await
    .unwrap();
    assert_eq!(gate_rows, 0, "the replay's calls are metered once");

    // the raised ceiling completes the baseline
    let (s, run) = w
        .start_run(&inst, json!({"cost_ceiling_cents": 1000}))
        .await;
    assert_eq!(s, StatusCode::OK, "{run}");
    assert_eq!(run["status"], json!("complete"), "{run}");

    let climbs_uri = w.base(&format!("/{}/climbs", id(&inst)));
    let (s, climb) = w
        .call(
            &w.designer,
            "POST",
            &climbs_uri,
            json!({
                "goal": {"target": "gate_decision", "direction": "higher"},
                "stopping": "manual", "delta": 1.0, "reps": 1,
                "approve_each_round": false, "cost_ceiling_cents": 12
            }),
        )
        .await;
    assert_eq!(s, StatusCode::CREATED, "{climb}");
    w.approve(&inst, &climb["plan_signoff_id"]).await;
    let round_uri = w.base(&format!("/{}/climbs/{}/round", id(&inst), id(&climb)));
    let round = json!({
        "prediction": {
            "metric": "gate_decision", "direction": "higher", "interval": [0.5, 1.0],
            "falsifier": "held-out delta below 1.0"
        },
        "change_md": "a round"
    });
    // 11 cents after the first slot, 22 after the second: the third never runs
    let (s, r1) = w.call(&w.designer, "POST", &round_uri, round.clone()).await;
    assert_eq!(s, StatusCode::CREATED, "{r1}");
    assert_eq!(r1["status"], json!("partial"), "{r1}");
    assert_eq!(r1["decision"], json!("revert"), "{r1}");
    assert_eq!(r1["reason"], json!("cost_ceiling_reached"), "{r1}");
    let (s, b) = w.call(&w.designer, "POST", &round_uri, round).await;
    assert_eq!(
        (s, code(&b)),
        (StatusCode::CONFLICT, "round_admission_ceiling"),
        "{b}"
    );
}

/// A `chat_turn` case runs one isolated test turn through B4's probe turn on the job's draft design (fake
/// qualify model + stub shop), stores reply/citations/operations/handover as the output the deterministic
/// graders read, meters the probe's model call once (`eval_subject` under the run: one ledger row, one outbox row,
/// its tokens once in the usage report), and writes no conversation, case or operation_call row.
#[tokio::test]
async fn chat_turn_subject_runs_an_isolated_probe_turn() {
    use crate::common::platform;
    use agent_api::design::DraftRef;
    use agent_api::runtime::routes::DEMO_STUB_INSTANCE;
    let (base, _seen) = fake_chat_judge(
        200,
        vec![
            r#"{"context_space": "retail:order-support:order_status", "slots": {"order_id": "RET-01"}}"#,
        ],
        "qualify-m",
    )
    .await;
    let name = format!("eval-chat-{}", Uuid::new_v4().simple());
    let vars = crate::redis_env::api_vars(&name).await;
    let metering_url = crate::redis_env::url().await;
    let e = common::env_with(|v| {
        v.extend(vars);
        common::services::with_keys(v);
        v.insert("METERING_EMIT_ENABLED".into(), "true".into());
        v.insert("METERING_REDIS_URL".into(), metering_url.clone());
    })
    .await;
    let f = crate::b4::support::new_job(&e).await;
    crate::b4::support::route_prod(&e, &f).await;
    let tenant = f.tenant;
    let job_key = f.job.job_key.clone();
    common::services::llm_small(&e, tenant, &base, "qualify-m", "sk-test").await;
    platform::stub_shop(&e, tenant, DEMO_STUB_INSTANCE).await;
    crate::b4::support::route_instance(
        &e,
        &f,
        DEMO_STUB_INSTANCE,
        &[("order", "read"), ("case", "create")],
    )
    .await;
    let tok = common::design_contract::release_manager(&e, &f).await;
    crate::b4::support::disable_gates(&e, &f, &tok).await;
    let (s, b) = send(
        &e.app,
        req(
            "PUT",
            &format!("/api/jobs/{job_key}/target"),
            Some(&tok),
            json!({"selection": common::design_contract::cuttable_selection(), "expected_updated_at": null}),
        ),
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{b}");
    let step = json!({
        "step_number": 1, "phase": 0, "name": "order", "operation": "order.read", "variant": null,
        "modality": "observe", "side_effect": "R", "identity_level": "2", "confirm_back": false,
        "gate": false, "args": {"order_id": "$order_id"},
    });
    let mut at = DraftRef::new();
    at.insert("name".into(), json!("order_status_read"));
    common::design_contract::tracked_set(
        &e,
        &f,
        "procedure",
        &at,
        Some(json!([{
            "version": 1, "status": "PUBLISHED", "context_space": "retail:order-support:order_status",
            "description": "Read the order", "reviewers": [], "released_in": null, "pddl_domain": null,
            "steps": [step],
            "success_criteria": [{"id": "order", "fact": "steps.order.outcome", "op": "eq", "value": "ok"}],
            "tool_requirements": ["order.read"],
        }])),
    )
    .await;
    let designer_sub = format!("u-designer-{}", tenant.simple());
    insert_user(&e.owner, &designer_sub, tenant, "job_designer").await;
    let admin_sub = format!("u-admin-{}", tenant.simple());
    insert_user(&e.owner, &admin_sub, tenant, "tenant_admin").await;
    sqlx::query("UPDATE tenants SET licence_id = 'lic-eval' WHERE id = $1")
        .bind(tenant)
        .execute(&e.owner)
        .await
        .unwrap();
    let w = W {
        e,
        tenant,
        designer: person(&designer_sub, &[]),
        admin: person(&admin_sub, &[]),
        observer: person(&designer_sub, &[]),
        job: job_key,
    };
    let inst = w
        .create_instrument(json!({
            "name": "order status chat",
            "subject_kind": "chat_turn",
            "model_ref": "qualify-m"
        }))
        .await;
    w.create_case(
        &inst,
        json!({
            "input": {"message": "Where is my order RET-01?"},
            "expected": {"reply": "Your order is", "handover": false},
            "tags": ["order_status"]
        }),
    )
    .await;
    w.create_metric(
        &inst,
        json!({
            "key": "reply_contains", "role": "quality", "kind": "binary", "label": "Reply",
            "grader_kind": "deterministic",
            "grader": {"check": "contains", "field": "reply"}
        }),
    )
    .await;
    w.create_metric(
        &inst,
        json!({
            "key": "no_handover", "role": "quality", "kind": "binary", "label": "No handover",
            "grader_kind": "deterministic",
            "grader": {"check": "handover", "field": "handover"}
        }),
    )
    .await;
    w.create_metric(
        &inst,
        json!({
            "key": "tokens_in", "role": "perf", "kind": "float", "better": "lower", "label": "Tokens in",
            "unit": "tokens", "grader_kind": "none", "grader": {"source": "tokens_in"}
        }),
    )
    .await;
    w.draw_split(&inst, "s").await;
    w.create_version(&inst, json!({})).await;
    w.sign_off_ready(&inst).await;
    let (s, run) = w.start_run(&inst, json!({})).await;
    assert_eq!(s, StatusCode::CREATED, "{run}");
    assert_eq!(run["status"], json!("complete"), "{run}");
    let detail = w.run_detail(&inst, id(&run)).await;
    assert_eq!(detail["report"]["graded"], json!(1), "{detail}");
    for m in detail["report"]["metrics"].as_array().unwrap() {
        assert_eq!(m["mean"], json!(1.0), "{m}");
    }
    assert_eq!(
        detail["report"]["perf"][0]["key"],
        json!("tokens_in"),
        "{detail}"
    );
    assert_eq!(
        detail["report"]["perf"][0]["mean"],
        json!(12.0),
        "the perf metric is measured from the slot's usage: {detail}"
    );
    let run_id = Uuid::parse_str(id(&run)).unwrap();
    let (raw, served, usage): (String, String, Value) = sqlx::query_as(
        "SELECT t.raw_output, r.served_model, r.usage FROM eval_trace t \
         JOIN eval_case_result r ON r.run_id = t.run_id AND r.case_id = t.case_id AND r.rep = t.rep \
         WHERE t.run_id = $1",
    )
    .bind(run_id)
    .fetch_one(&w.e.owner)
    .await
    .unwrap();
    let out: Value = serde_json::from_str(&raw).unwrap();
    assert!(
        out["reply"]
            .as_str()
            .unwrap_or("")
            .starts_with("Your order is"),
        "{out}"
    );
    assert_eq!(out["handover"], json!(false), "{out}");
    assert_eq!(out["ran"], json!(["order.read"]), "{out}");
    assert_eq!(out["would_call"], json!([]), "{out}");
    assert_eq!(served, "qualify-m");
    assert_eq!(usage["tokens_in"], json!(12));
    // every row of the tenant, whatever its source: the one model call is one row
    let ledger: Vec<(String, String, Option<Uuid>, i64, i64)> = sqlx::query_as(
        "SELECT source, \"use\", eval_run_id, tokens_in, tokens_out FROM usage_event \
         WHERE tenant_id = $1",
    )
    .bind(tenant)
    .fetch_all(&w.e.owner)
    .await
    .unwrap();
    assert_eq!(
        ledger,
        vec![(
            "eval".to_owned(),
            "eval_subject".to_owned(),
            Some(run_id),
            12,
            5
        )]
    );
    assert_eq!(
        detail["report"]["cost"]["total"],
        json!(17.0),
        "the run's cost is the call's tokens: {detail}"
    );
    let (s, report) = w
        .read(&w.admin, "/api/tenant/usage?window=7&group=job")
        .await;
    assert_eq!(s, StatusCode::OK, "{report}");
    assert_eq!(report["totals"]["tokens"], json!(17), "{report}");
    let outbox: Vec<Option<String>> = sqlx::query_scalar(
        "SELECT fields ->> 'license_id' FROM metering_outbox WHERE tenant_id = $1",
    )
    .bind(tenant)
    .fetch_all(&w.e.owner)
    .await
    .unwrap();
    assert_eq!(outbox, vec![Some("lic-eval".to_owned())], "billed once");
    let convs: i64 = sqlx::query_scalar("SELECT count(*) FROM conversation WHERE tenant_id = $1")
        .bind(tenant)
        .fetch_one(&w.e.owner)
        .await
        .unwrap();
    assert_eq!(convs, 0, "a chat_turn eval writes no conversation");
    let ops: i64 = sqlx::query_scalar("SELECT count(*) FROM operation_call WHERE tenant_id = $1")
        .bind(tenant)
        .fetch_one(&w.e.owner)
        .await
        .unwrap();
    assert_eq!(ops, 0, "a chat_turn eval writes no operation_call");
}

/// The audit runs the oracle/null/judge-guard controls and the mechanical checklist, records findings, and never
/// edits the instrument; a person accepts or dismisses a finding once.
#[tokio::test]
async fn audit_records_controls_checklist_and_findings_without_editing_the_instrument() {
    let w = world().await;
    let inst = w
        .create_instrument(json!({
            "name": "audit inst",
            "subject_kind": "scripted",
            "model_ref": "subject-m1"
        }))
        .await;
    for (m, o) in [("q1", "yes"), ("q2", "no"), ("q3", "yes"), ("q4", "no")] {
        w.create_case(
            &inst,
            json!({
                "input": {"message": m, "subject_output": o},
                "expected": o,
                "tags": ["alpha"]
            }),
        )
        .await;
    }
    w.create_metric(&inst, exact_metric("acc")).await;
    w.create_metric(
        &inst,
        json!({
            "key": "rubric_judge", "role": "quality", "kind": "judge", "label": "Rubric",
            "grader_kind": "rubric", "rubric": "Does it answer?",
            "grader": {"model": "judge-m2", "judge_service": "llm_small"}
        }),
    )
    .await;
    w.draw_split(&inst, "audit-seed").await;
    let v1 = w.create_version(&inst, json!({})).await;
    let digest = v1["digest"].as_str().unwrap().to_owned();
    let cases_before = w.cases(&inst).await;
    let audit_uri = w.base(&format!("/{}/audits", id(&inst)));
    let (s, audit) = w.call(&w.designer, "POST", &audit_uri, json!({})).await;
    assert_eq!(s, StatusCode::CREATED, "{audit}");
    assert_eq!(audit["audit"]["status"], json!("complete"), "{audit}");
    assert_eq!(
        audit["audit"]["instrument_digest"],
        json!(digest),
        "{audit}"
    );
    assert_eq!(
        audit["audit"]["controls"]["oracle"]["status"],
        json!("pass"),
        "{audit}"
    );
    assert_eq!(
        audit["audit"]["controls"]["null"]["status"],
        json!("pass"),
        "{audit}"
    );
    assert_eq!(
        audit["audit"]["controls"]["judge_guard"]["status"],
        json!("pass"),
        "{audit}"
    );
    assert_eq!(
        audit["audit"]["summary"]["controls_pass"],
        json!(true),
        "{audit}"
    );
    assert_eq!(
        audit["audit"]["summary"]["findings"],
        json!(0),
        "a clean instrument yields no findings: {audit}"
    );
    assert_eq!(audit["findings"], json!([]));
    // the audit never edits the instrument or its cases
    assert_eq!(w.cases(&inst).await, cases_before, "cases untouched");
    let (s, v) = w
        .read(
            &w.designer,
            &w.base(&format!("/{}/versions/{}", id(&inst), id(&v1))),
        )
        .await;
    assert_eq!(s, StatusCode::OK, "{v}");
    assert_eq!(v["digest"], json!(digest));
    // list/get reads
    let (s, list) = w.read(&w.observer, &audit_uri).await;
    assert_eq!(s, StatusCode::OK, "{list}");
    assert_eq!(list["items"].as_array().map(Vec::len), Some(1), "{list}");
    let audit_id = id(&audit["audit"]).to_owned();
    let (s, got) = w
        .read(
            &w.observer,
            &w.base(&format!("/{}/audits/{audit_id}", id(&inst))),
        )
        .await;
    assert_eq!(s, StatusCode::OK, "{got}");
    assert_eq!(got["audit"]["id"], json!(audit_id));

    // add a metric: the recomputed digest no longer matches the frozen version, so the next audit records a
    // finding (the case set itself is frozen once the split is locked)
    w.create_metric(&inst, exact_metric("acc2")).await;
    let (s, audit2) = w.call(&w.designer, "POST", &audit_uri, json!({})).await;
    assert_eq!(s, StatusCode::CREATED, "{audit2}");
    assert_eq!(
        audit2["audit"]["summary"]["checklist_pass"],
        json!(false),
        "{audit2}"
    );
    let finding = audit2["findings"]
        .as_array()
        .unwrap()
        .iter()
        .find(|f| f["code"] == json!("digest_matches"))
        .unwrap_or_else(|| panic!("a digest_matches finding: {audit2}"));
    assert_eq!(finding["severity"], json!("fail"));
    assert_eq!(finding["decision"], json!("open"));
    let audit2_id = id(&audit2["audit"]).to_owned();
    let finding_id = id(finding).to_owned();
    let decide_uri = w.base(&format!(
        "/{}/audits/{audit2_id}/findings/{finding_id}/decide",
        id(&inst)
    ));
    let (s, b) = w
        .call(
            &w.designer,
            "POST",
            &decide_uri,
            json!({"decision": "maybe"}),
        )
        .await;
    assert_eq!(
        (s, code(&b)),
        (StatusCode::UNPROCESSABLE_ENTITY, "invalid_decision"),
        "{b}"
    );
    let (s, b) = w
        .call(
            &w.designer,
            "POST",
            &decide_uri,
            json!({"decision": "accepted", "note": "expected while drafting"}),
        )
        .await;
    assert_eq!(s, StatusCode::OK, "{b}");
    assert_eq!(b["finding"]["decision"], json!("accepted"));
    assert_eq!(
        b["finding"]["decision_note"],
        json!("expected while drafting")
    );
    assert!(b["finding"]["decided_by"].as_str().is_some());
    let (s, b) = w
        .call(
            &w.designer,
            "POST",
            &decide_uri,
            json!({"decision": "dismissed"}),
        )
        .await;
    assert_eq!(
        (s, code(&b)),
        (StatusCode::CONFLICT, "finding_decided"),
        "{b}"
    );
    // starting an audit is a job_designer write
    let (s, b) = w.call(&w.observer, "POST", &audit_uri, json!({})).await;
    assert_eq!(
        (s, b["error"]["missing_role"].as_str()),
        (StatusCode::FORBIDDEN, Some("job_designer")),
        "{b}"
    );
}

/// A human metric parks the slot at `pending_label`; a person scores it once and the slot becomes `ok`.
#[tokio::test]
async fn human_metric_parks_pending_label_and_a_person_scores_it() {
    let w = world().await;
    let inst = w
        .create_instrument(json!({
            "name": "human inst",
            "subject_kind": "scripted",
            "model_ref": "m1"
        }))
        .await;
    w.create_case(
        &inst,
        json!({
            "input": {"message": "q", "subject_output": "answer"},
            "expected": "answer",
            "tags": ["solo"]
        }),
    )
    .await;
    w.create_metric(
        &inst,
        json!({
            "key": "human_quality", "role": "quality", "kind": "judge", "label": "Human",
            "grader_kind": "human"
        }),
    )
    .await;
    w.draw_split(&inst, "s").await;
    w.create_version(&inst, json!({})).await;
    w.sign_off_ready(&inst).await;
    let (s, run) = w.start_run(&inst, json!({})).await;
    assert_eq!(s, StatusCode::CREATED, "{run}");
    assert_eq!(run["status"], json!("complete"), "{run}");
    let detail = w.run_detail(&inst, id(&run)).await;
    assert_eq!(detail["report"]["pending_label"], json!(1), "{detail}");
    assert_eq!(detail["report"]["metrics"][0]["mean"], Value::Null);
    let case_id = w.cases(&inst).await[0]["id"].as_str().unwrap().to_owned();
    let human_uri = w.base(&format!(
        "/{}/runs/{}/results/{case_id}/0/human",
        id(&inst),
        id(&run)
    ));
    let (s, b) = w
        .call(&w.observer, "POST", &human_uri, json!({"score": 0.7}))
        .await;
    assert_eq!(s, StatusCode::FORBIDDEN, "{b}");
    let (s, b) = w
        .call(&w.designer, "POST", &human_uri, json!({"score": 1.5}))
        .await;
    assert_eq!(
        (s, code(&b)),
        (StatusCode::UNPROCESSABLE_ENTITY, "invalid_score"),
        "{b}"
    );
    let (s, b) = w
        .call(&w.designer, "POST", &human_uri, json!({"score": 0.7}))
        .await;
    assert_eq!(s, StatusCode::OK, "{b}");
    assert_eq!(b["status"], json!("ok"));
    assert_eq!(b["grade"]["human_quality"], json!(0.7));
    let detail = w.run_detail(&inst, id(&run)).await;
    assert_eq!(detail["report"]["graded"], json!(1), "{detail}");
    assert_eq!(detail["report"]["pending_label"], json!(0), "{detail}");
    assert_eq!(
        detail["report"]["metrics"][0]["mean"],
        json!(0.7),
        "{detail}"
    );
    let (s, b) = w
        .call(&w.designer, "POST", &human_uri, json!({"score": 0.4}))
        .await;
    assert_eq!(
        (s, code(&b)),
        (StatusCode::CONFLICT, "not_pending_label"),
        "{b}"
    );
}

/// With two human metrics the slot waits for both scores: the first leaves it `pending_label`, the second completes it.
#[tokio::test]
async fn a_slot_stays_pending_until_every_human_metric_is_scored() {
    let w = world().await;
    let inst = w
        .create_instrument(json!({
            "name": "two humans",
            "subject_kind": "scripted",
            "model_ref": "m1"
        }))
        .await;
    w.create_case(
        &inst,
        json!({
            "input": {"message": "q", "subject_output": "answer"},
            "expected": "answer",
            "tags": ["solo"]
        }),
    )
    .await;
    for key in ["tone", "accuracy"] {
        w.create_metric(
            &inst,
            json!({
                "key": key, "role": "quality", "kind": "judge", "label": key,
                "grader_kind": "human"
            }),
        )
        .await;
    }
    w.draw_split(&inst, "s").await;
    w.create_version(&inst, json!({})).await;
    w.sign_off_ready(&inst).await;
    let (s, run) = w.start_run(&inst, json!({})).await;
    assert_eq!(s, StatusCode::CREATED, "{run}");
    let case_id = w.cases(&inst).await[0]["id"].as_str().unwrap().to_owned();
    let human_uri = w.base(&format!(
        "/{}/runs/{}/results/{case_id}/0/human",
        id(&inst),
        id(&run)
    ));
    let (s, b) = w
        .call(
            &w.designer,
            "POST",
            &human_uri,
            json!({"metric": "tone", "score": 0.7}),
        )
        .await;
    assert_eq!(s, StatusCode::OK, "{b}");
    assert_eq!(b["status"], json!("pending_label"), "{b}");
    let detail = w.run_detail(&inst, id(&run)).await;
    assert_eq!(detail["report"]["pending_label"], json!(1), "{detail}");
    let (s, b) = w
        .call(
            &w.designer,
            "POST",
            &human_uri,
            json!({"metric": "accuracy", "score": 0.4}),
        )
        .await;
    assert_eq!(s, StatusCode::OK, "{b}");
    assert_eq!(b["status"], json!("ok"), "{b}");
    assert_eq!(b["grade"], json!({"tone": 0.7, "accuracy": 0.4}), "{b}");
    let detail = w.run_detail(&inst, id(&run)).await;
    assert_eq!(detail["report"]["pending_label"], json!(0), "{detail}");
    assert_eq!(detail["report"]["graded"], json!(1), "{detail}");
    let (s, b) = w
        .call(
            &w.designer,
            "POST",
            &human_uri,
            json!({"metric": "tone", "score": 0.1}),
        )
        .await;
    assert_eq!(
        (s, code(&b)),
        (StatusCode::CONFLICT, "not_pending_label"),
        "{b}"
    );
}

/// The export is JSONL over the run's results and traces, never contains the answer key, and hides held-out rows
/// from a caller without `job_designer`.
#[tokio::test]
async fn export_is_jsonl_without_the_answer_key_and_hides_held_out_from_non_approvers() {
    let w = world().await;
    let inst = w
        .create_instrument(json!({"name": "export inst", "subject_kind": "scripted"}))
        .await;
    let secret = "EXPORT-KEY-7c1-DO-NOT-EMIT";
    w.create_case(
        &inst,
        json!({
            "input": {"message": "q1", "subject_output": "a1"},
            "expected": secret,
            "tags": ["alpha"]
        }),
    )
    .await;
    w.create_case(
        &inst,
        json!({
            "input": {"message": "q2", "subject_output": "a2"},
            "expected": "a2",
            "tags": ["alpha"]
        }),
    )
    .await;
    w.create_metric(&inst, exact_metric("acc")).await;
    w.draw_split(&inst, "export-seed").await;
    w.create_version(&inst, json!({})).await;
    w.sign_off_ready(&inst).await;
    let (s, run) = w.start_run(&inst, json!({})).await;
    assert_eq!(s, StatusCode::CREATED, "{run}");
    let uri = w.base(&format!("/{}/runs/{}/export", id(&inst), id(&run)));
    let (s, v) = w.read(&w.designer, &uri).await;
    assert_eq!(s, StatusCode::OK, "{v}");
    let text = v.as_str().expect("JSONL body").to_owned();
    assert!(
        !text.contains(secret),
        "the answer key is never exported: {text}"
    );
    let lines: Vec<Value> = text
        .lines()
        .map(|line| serde_json::from_str(line).expect("jsonl line"))
        .collect();
    assert_eq!(lines[0]["type"], json!("export"));
    assert_eq!(lines[0]["held_out_hidden"], json!(0));
    assert!(
        lines
            .iter()
            .filter(|l| l["type"] == json!("result"))
            .count()
            == 2,
        "{lines:?}"
    );
    assert!(
        lines.iter().filter(|l| l["type"] == json!("trace")).count() == 2,
        "{lines:?}"
    );
    let (s, v) = w.read(&w.observer, &uri).await;
    assert_eq!(s, StatusCode::OK, "{v}");
    let text = v.as_str().expect("JSONL body").to_owned();
    let lines: Vec<Value> = text
        .lines()
        .map(|line| serde_json::from_str(line).expect("jsonl line"))
        .collect();
    assert_eq!(lines[0]["held_out_hidden"], json!(1), "{lines:?}");
    assert!(
        lines
            .iter()
            .filter(|l| l["type"] == json!("result"))
            .all(|l| l["split"] == json!("train")),
        "{lines:?}"
    );
    assert!(
        lines.iter().filter(|l| l["type"] == json!("trace")).count() == 1,
        "{lines:?}"
    );
}

#[tokio::test]
async fn regrade_reads_the_stored_trace_under_a_new_version() {
    let w = world().await;
    let inst = w
        .create_instrument(json!({"name": "regrade inst", "subject_kind": "scripted"}))
        .await;
    let case = w
        .create_case(
            &inst,
            json!({
                "input": {"message": "q", "subject_output": "the order is on its way"},
                "expected": "on its way",
                "tags": ["solo"]
            }),
        )
        .await;
    w.create_metric(
        &inst,
        json!({
            "key": "acc", "role": "quality", "kind": "binary", "label": "Acc",
            "grader_kind": "deterministic", "grader": {"check": "contains"}
        }),
    )
    .await;
    w.draw_split(&inst, "s").await;
    let v1 = w.create_version(&inst, json!({})).await;
    w.sign_off_ready(&inst).await;
    let (s, baseline) = w.start_run(&inst, json!({})).await;
    assert_eq!(s, StatusCode::CREATED, "{baseline}");
    let base_id = id(&baseline).to_owned();
    let base_uri = w.base(&format!("/{}/runs/{base_id}", id(&inst)));
    let (s, b) = w
        .call(
            &w.designer,
            "POST",
            &format!("{base_uri}/regrade"),
            json!({}),
        )
        .await;
    assert_eq!(
        (s, code(&b)),
        (StatusCode::CONFLICT, "version_unchanged"),
        "{b}"
    );
    // Freeze a new gold and rewrite the stored trace output through the owner pool, then edit the grader and
    // create version 2. A regrade must score the stored trace output without calling the subject again: the subject
    // would still answer "the order is on its way", which no longer matches the frozen gold.
    let case_id = Uuid::parse_str(id(&case)).unwrap();
    let new_key = "hidden-regrade-output";
    sqlx::query("UPDATE eval_case SET expected = $1 WHERE id = $2")
        .bind(json!(new_key))
        .bind(case_id)
        .execute(&w.e.owner)
        .await
        .unwrap();
    sqlx::query(
        "UPDATE eval_trace SET raw_output = $1, \
                sha256 = encode(sha256(convert_to($1, 'UTF8')), 'hex'), bytes = $2 WHERE case_id = $3",
    )
    .bind(new_key)
    .bind(new_key.len() as i32)
    .bind(case_id)
    .execute(&w.e.owner)
    .await
    .unwrap();
    sqlx::query("UPDATE eval_metric SET grader = $1 WHERE key = 'acc'")
        .bind(json!({"check": "exact"}))
        .execute(&w.e.owner)
        .await
        .unwrap();
    let v2 = w.create_version(&inst, json!({})).await;
    assert_ne!(v2["digest"], v1["digest"]);
    let (s, body) = w
        .call(
            &w.designer,
            "POST",
            &format!("{base_uri}/regrade"),
            json!({"change_md": "grader fix and frozen gold"}),
        )
        .await;
    assert_eq!(s, StatusCode::CREATED, "{body}");
    assert_eq!(body["regradable_slots"], json!(1));
    assert_eq!(body["not_regradable"], json!([]));
    assert_eq!(body["variant"], json!("v1"));
    let new_run_id = body["run"]["id"].as_str().unwrap().to_owned();
    let detail = w.run_detail(&inst, &new_run_id).await;
    assert_eq!(detail["run"]["status"], json!("complete"), "{detail}");
    assert_eq!(
        detail["report"]["metrics"][0]["mean"],
        json!(1.0),
        "the regrade scored the stored trace output, not a fresh subject call: {detail}"
    );
    let usage: i64 = sqlx::query_scalar("SELECT count(*) FROM usage_event WHERE eval_run_id = $1")
        .bind(Uuid::parse_str(&new_run_id).unwrap())
        .fetch_one(&w.e.owner)
        .await
        .unwrap();
    assert_eq!(usage, 0, "a regrade spends no subject tokens");
    // the source run's own score is untouched
    let old = w.run_detail(&inst, &base_id).await;
    assert_eq!(old["report"]["metrics"][0]["mean"], json!(1.0));
    // resuming the same regrade maps onto the same variant instead of minting a second run
    let (s, again) = w
        .call(
            &w.designer,
            "POST",
            &format!("{base_uri}/regrade"),
            json!({}),
        )
        .await;
    assert_eq!(s, StatusCode::OK, "{again}");
    assert_eq!(again["variant"], json!("v1"));
}

/// The three-case climb fixture: a singleton `solo` stratum (train) and a `pair` stratum (one train, one test), all
/// answering `no` at baseline and `yes` from the listed rounds on.
async fn climb_fixture(w: &W, by_round: Value) -> (Value, String, String) {
    let inst = w
        .create_instrument(json!({"name": "climb inst", "subject_kind": "scripted"}))
        .await;
    w.create_metric(&inst, exact_metric("acc")).await;
    let input = |message: &str| {
        json!({
            "message": message,
            "subject_output": "no",
            "subject_output_by_round": by_round.clone()
        })
    };
    w.create_case(
        &inst,
        json!({"input": input("solo"), "expected": "yes", "tags": ["solo"]}),
    )
    .await;
    w.create_case(
        &inst,
        json!({"input": input("p1"), "expected": "yes", "tags": ["pair"]}),
    )
    .await;
    w.create_case(
        &inst,
        json!({"input": input("p2"), "expected": "yes", "tags": ["pair"]}),
    )
    .await;
    w.draw_split(&inst, "seed").await;
    w.create_version(&inst, json!({})).await;
    w.sign_off_ready(&inst).await;
    let (s, baseline) = w.start_run(&inst, json!({})).await;
    assert_eq!(s, StatusCode::CREATED, "{baseline}");
    assert_eq!(baseline["status"], json!("complete"), "{baseline}");
    let test_case = w
        .cases(&inst)
        .await
        .into_iter()
        .find(|c| c["split"] == json!("test"))
        .expect("a test case");
    (inst, id(&baseline).to_owned(), id(&test_case).to_owned())
}

#[tokio::test]
async fn climb_guards_keep_revert_triage_refusal_stop_and_compare() {
    let w = world().await;
    let by_round = json!({"1": "yes", "2": "yes", "3": "yes", "4": "yes"});
    let (inst, baseline_id, test_case_id) = climb_fixture(&w, by_round).await;
    let climbs_uri = w.base(&format!("/{}/climbs", id(&inst)));
    let goal = json!({"target": "acc", "direction": "higher"});
    let create = |extra: Value| {
        let mut body = json!({
            "goal": goal.clone(),
            "stopping": "manual",
            "delta": 1.0,
            "reps": 1,
            "approve_each_round": false,
            "off_limits": ["forbidden/"]
        });
        if let Some(extra) = extra.as_object()
            && let Some(obj) = body.as_object_mut()
        {
            for (k, v) in extra {
                obj.insert(k.clone(), v.clone());
            }
        }
        body
    };
    // a delta under the noise floor for one held-out case is refused with the floor
    let (s, b) = w
        .call(
            &w.designer,
            "POST",
            &climbs_uri,
            create(json!({"delta": 0.5})),
        )
        .await;
    assert_eq!(
        (s, code(&b)),
        (StatusCode::UNPROCESSABLE_ENTITY, "delta_below_noise"),
        "{b}"
    );
    // plateau_k below 3 is refused
    let (s, b) = w
        .call(
            &w.designer,
            "POST",
            &climbs_uri,
            create(json!({"stopping": "plateau", "plateau_k": 2})),
        )
        .await;
    assert_eq!(
        (s, code(&b)),
        (StatusCode::UNPROCESSABLE_ENTITY, "invalid_stopping"),
        "{b}"
    );
    let (s, climb) = w
        .call(&w.designer, "POST", &climbs_uri, create(json!({})))
        .await;
    assert_eq!(s, StatusCode::CREATED, "{climb}");
    assert_eq!(climb["status"], json!("planned"));
    let climb_id = id(&climb).to_owned();
    let plan_sid = climb["plan_signoff_id"].as_str().unwrap().to_owned();
    let round_uri = w.base(&format!("/{}/climbs/{climb_id}/round", id(&inst)));
    // no round before the plan is signed
    let (s, b) = w.call(&w.designer, "POST", &round_uri, json!({})).await;
    assert_eq!((s, code(&b)), (StatusCode::CONFLICT, "plan_pending"), "{b}");
    let row = w.approve(&inst, &json!(plan_sid)).await;
    assert_eq!(row["status"], json!("approved"));
    let prediction = json!({
        "metric": "acc", "direction": "higher", "interval": [0.5, 1.0],
        "falsifier": "held-out delta below 1.0"
    });
    // one hypothesis: the prediction must name the climb's target
    let (s, b) = w
        .call(
            &w.designer,
            "POST",
            &round_uri,
            json!({"prediction": {"metric": "other", "direction": "higher", "interval": [0.5, 1.0], "falsifier": "x"},
                   "change_md": "x"}),
        )
        .await;
    assert_eq!(
        (s, code(&b)),
        (StatusCode::UNPROCESSABLE_ENTITY, "one_hypothesis"),
        "{b}"
    );
    // the prediction's best case must clear the climb's band
    let (s, b) = w
        .call(
            &w.designer,
            "POST",
            &round_uri,
            json!({"prediction": {"metric": "acc", "direction": "higher", "interval": [0.0, 0.5], "falsifier": "x"},
                   "change_md": "x"}),
        )
        .await;
    assert_eq!(
        (s, code(&b)),
        (StatusCode::CONFLICT, "change_below_floor"),
        "{b}"
    );
    // an off-limits prefix in the patch is refused
    let (s, b) = w
        .call(
            &w.designer,
            "POST",
            &round_uri,
            json!({"prediction": prediction, "change_md": "x", "change_patch": "diff --git a/forbidden/x b/forbidden/x"}),
        )
        .await;
    assert_eq!(
        (s, code(&b)),
        (StatusCode::UNPROCESSABLE_ENTITY, "off_limits"),
        "{b}"
    );
    // an analysis trace id from the held-out split is refused
    let (_, trace) = w
        .read(
            &w.designer,
            &w.base(&format!(
                "/{}/runs/{baseline_id}/results/{test_case_id}/0/trace",
                id(&inst)
            )),
        )
        .await;
    let trace_id = trace["trace_id"].clone();
    let (s, b) = w
        .call(
            &w.designer,
            "POST",
            &round_uri,
            json!({"prediction": prediction, "change_md": "x", "analysis_trace_ids": [trace_id]}),
        )
        .await;
    assert_eq!(
        (s, code(&b)),
        (StatusCode::UNPROCESSABLE_ENTITY, "test_transcript_in_round"),
        "{b}"
    );
    // round 1 lifts train and held-out → keep
    let (s, r1) = w
        .call(
            &w.designer,
            "POST",
            &round_uri,
            json!({"prediction": prediction, "change_md": "round one"}),
        )
        .await;
    assert_eq!(s, StatusCode::CREATED, "{r1}");
    assert_eq!(r1["decision"], json!("keep"), "{r1}");
    assert_eq!(r1["reason"], Value::Null);
    let round1_run = r1["run_id"].as_str().unwrap().to_owned();
    let (_, got) = w
        .read(
            &w.designer,
            &w.base(&format!("/{}/climbs/{climb_id}", id(&inst))),
        )
        .await;
    assert_eq!(got["best_round"], json!(1));
    assert_eq!(got["best_test_score"], json!(1.0));
    assert_eq!(got["rounds"].as_array().map(Vec::len), Some(1));
    // rounds 2 and 3 do not move the number → flat (no_change)
    for expected_streak in 1..=2 {
        let (s, r) = w
            .call(
                &w.designer,
                "POST",
                &round_uri,
                json!({"prediction": prediction, "change_md": format!("flat {expected_streak}")}),
            )
            .await;
        assert_eq!(s, StatusCode::CREATED, "{r}");
        assert_eq!(r["decision"], json!("revert"), "{r}");
        assert_eq!(r["reason"], json!("no_change"), "{r}");
    }
    // after two flat rounds a content round must categorise
    let (s, b) = w
        .call(
            &w.designer,
            "POST",
            &round_uri,
            json!({"prediction": prediction, "change_md": "no buckets"}),
        )
        .await;
    assert_eq!(
        (s, code(&b)),
        (StatusCode::UNPROCESSABLE_ENTITY, "buckets_required"),
        "{b}"
    );
    // the categorisation round succeeds (no prediction) and counts toward the flat streak
    let (s, r4) = w
        .call(
            &w.designer,
            "POST",
            &round_uri,
            json!({"buckets": [{"bucket": "harness", "count": 1, "line": "a gate timed out"}]}),
        )
        .await;
    assert_eq!(s, StatusCode::CREATED, "{r4}");
    assert_eq!(r4["decision"], json!("revert"), "{r4}");
    // after three flat rounds a further content round is refused
    let (s, b) = w
        .call(
            &w.designer,
            "POST",
            &round_uri,
            json!({"prediction": prediction, "change_md": "fourth content round"}),
        )
        .await;
    assert_eq!(
        (s, code(&b)),
        (StatusCode::CONFLICT, "content_round_refused"),
        "{b}"
    );
    // a categorisation round that names an unknown bucket is refused
    let (s, b) = w
        .call(
            &w.designer,
            "POST",
            &round_uri,
            json!({"buckets": [{"bucket": "made_up", "count": 1, "line": "x"}]}),
        )
        .await;
    assert_eq!(
        (s, code(&b)),
        (StatusCode::UNPROCESSABLE_ENTITY, "invalid_buckets"),
        "{b}"
    );
    // stop writes the narrative and names the winner
    let stop_uri = w.base(&format!("/{}/climbs/{climb_id}/stop", id(&inst)));
    let (s, stopped) = w
        .call(&w.designer, "POST", &stop_uri, json!({"reason": "enough"}))
        .await;
    assert_eq!(s, StatusCode::OK, "{stopped}");
    assert_eq!(stopped["status"], json!("stopped"));
    assert_eq!(stopped["best_round"], json!(1));
    let narrative = stopped["narrative_md"].as_str().unwrap_or("");
    assert!(narrative.contains("Winner: round 1"), "{narrative}");
    assert!(narrative.contains("## What moved"), "{narrative}");
    assert!(narrative.contains("## What did not"), "{narrative}");
    // the paired comparison: baseline vs round 1 (McNemar over the 3 cases, all b-only)
    let compare_uri = w.base(&format!("/{}/climbs/{climb_id}/compare", id(&inst)));
    let (s, cmp) = w
        .call(
            &w.designer,
            "POST",
            &compare_uri,
            json!({"a_run_id": baseline_id, "b_run_id": round1_run}),
        )
        .await;
    assert_eq!(s, StatusCode::OK, "{cmp}");
    assert_eq!(cmp["comparable"], json!(true));
    assert_eq!(cmp["metric"], json!("acc"));
    assert_eq!(cmp["b_only"], json!(3));
    assert_eq!(cmp["a_only"], json!(0));
    assert_eq!(cmp["discordant"], json!(3));
    assert!(
        (cmp["p_value"].as_f64().unwrap() - 0.25).abs() < 1e-9,
        "{cmp}"
    );
    assert!((cmp["delta"].as_f64().unwrap() - 1.0).abs() < 1e-9, "{cmp}");
    assert_eq!(
        cmp["significant"],
        json!(false),
        "p = 0.25 is not significant: {cmp}"
    );
}

#[tokio::test]
async fn climb_round_signoff_awaiting_approval_resume_and_rounds_stopping() {
    let w = world().await;
    let by_round = json!({"1": "yes"});
    let (inst, _baseline_id, _test_case_id) = climb_fixture(&w, by_round).await;
    let climbs_uri = w.base(&format!("/{}/climbs", id(&inst)));
    let (s, climb) = w
        .call(
            &w.designer,
            "POST",
            &climbs_uri,
            json!({
                "goal": {"target": "acc", "direction": "higher"},
                "stopping": "rounds",
                "rounds": 1,
                "delta": 1.0,
                "reps": 1,
                "approve_each_round": true
            }),
        )
        .await;
    assert_eq!(s, StatusCode::CREATED, "{climb}");
    let climb_id = id(&climb).to_owned();
    let plan_sid = climb["plan_signoff_id"].as_str().unwrap().to_owned();
    let row = w.approve(&inst, &json!(plan_sid)).await;
    assert_eq!(row["status"], json!("approved"));
    let round_uri = w.base(&format!("/{}/climbs/{climb_id}/round", id(&inst)));
    let prediction = json!({
        "metric": "acc", "direction": "higher", "interval": [0.5, 1.0], "falsifier": "x"
    });
    // the round is created and parked for its own sign-off: 201 with awaiting_approval, nothing executed
    let (s, r1) = w
        .call(
            &w.designer,
            "POST",
            &round_uri,
            json!({"prediction": prediction, "change_md": "r1"}),
        )
        .await;
    assert_eq!(s, StatusCode::CREATED, "{r1}");
    let awaiting = r1["awaiting_approval"]
        .as_str()
        .expect("awaiting_approval")
        .to_owned();
    assert_eq!(r1["queued_jobs"], json!(0));
    assert_eq!(r1["status"], json!("queued"));
    let run_id = r1["run_id"].as_str().unwrap().to_owned();
    let detail = w.run_detail(&inst, &run_id).await;
    assert_eq!(detail["run"]["status"], json!("queued"));
    assert_eq!(detail["report"]["graded"], json!(0));
    // resuming before the decision is refused
    let (s, b) = w
        .call(&w.designer, "POST", &round_uri, json!({"round": 1}))
        .await;
    assert_eq!(
        (s, code(&b)),
        (StatusCode::CONFLICT, "awaiting_approval"),
        "{b}"
    );
    let row = w.approve(&inst, &json!(awaiting)).await;
    assert_eq!(row["status"], json!("approved"));
    // resuming after the approval executes the round and settles it
    let (s, resumed) = w
        .call(&w.designer, "POST", &round_uri, json!({"round": 1}))
        .await;
    assert_eq!(s, StatusCode::CREATED, "{resumed}");
    assert_eq!(resumed["status"], json!("complete"), "{resumed}");
    assert_eq!(resumed["decision"], json!("keep"), "{resumed}");
    // the declared round count is exhausted: the next round is refused
    let (s, b) = w
        .call(
            &w.designer,
            "POST",
            &round_uri,
            json!({"prediction": prediction, "change_md": "r2"}),
        )
        .await;
    assert_eq!(
        (s, code(&b)),
        (StatusCode::CONFLICT, "rounds_exhausted"),
        "{b}"
    );
    // a second climb is refused while this one is open
    let (s, b) = w
        .call(&w.designer, "POST", &climbs_uri, json!({
            "goal": {"target": "acc", "direction": "higher"}, "stopping": "manual", "delta": 1.0, "reps": 1
        }))
        .await;
    assert_eq!((s, code(&b)), (StatusCode::CONFLICT, "climb_open"), "{b}");
    let stop_uri = w.base(&format!("/{}/climbs/{climb_id}/stop", id(&inst)));
    let (s, stopped) = w.call(&w.designer, "POST", &stop_uri, json!({})).await;
    assert_eq!(s, StatusCode::OK, "{stopped}");
    assert_eq!(stopped["status"], json!("stopped"));
}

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
    designer: String,
    admin: String,
    observer: String,
    job: String,
}

async fn world() -> W {
    let e = common::env_bare().await;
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
        designer: person(&designer_sub, &[]),
        admin: person(&admin_sub, &[]),
        observer: person(&observer_sub, &[]),
        job,
    }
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
        let (s, b) = self.decide(inst, id(sid), &self.admin, "approve").await;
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
async fn judge_must_not_be_the_subject_and_an_unwired_judge_is_a_grader_failure() {
    for (judge_model, needle) in [("subject-m1", "judge model"), ("judge-m2", "not wired")] {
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

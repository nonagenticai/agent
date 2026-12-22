//! B8 T13 — draft validation (J17 "Test the draft"): scenarios compiled from the `use_case_card` rows of the job's
//! pinned stack (B8-4), probed on Production and on the draft through B4's `probe_turn`, judged by the job's `gates`
//! Laya. Real Postgres 18, the real router. The tenant's `llm_small` and `decision_model` services point at ONE
//! local fake: `/v1/chat/completions` (a fixed order-status qualification) and
//! `/v1/systemone` (the judge). The judge's answer follows the scenario's `expected` text, per call number (the run
//! judges the live reply first, then the draft's): `REGRESS` yes then no, `FIXED` no then yes, `ALWAYS_FAIL` no, else yes.
use crate::common::platform;
use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use agent_api::audit::Actor;
use agent_api::platform::db::{rows, tags};
use agent_api::platform::hooks::NoHooks;
use agent_api::platform::templates::TemplatePin;
use agent_api::platform_db::begin_platform;
use agent_model::kinds::{Kind, Op};
use axum::http::StatusCode;
use serde_json::{Value, json};
use uuid::Uuid;

use crate::common::design_contract::{self, ContractJob, DESIGNER};
use crate::common::{self, TestEnv, get, insert_user, person, send};

const TOKEN: &str = "laya-test-token";
const QUALIFIED: &str =
    r#"{"context_space": "retail:order-support:order_status", "slots": {"order_id": "RET-01"}}"#;
const PLACE: &str = "setting:actor";

#[derive(Default)]
struct Judge {
    calls: Mutex<HashMap<String, usize>>,
}

/// The next answer for a scenario's `expected` text, per call number (live reply first, then draft).
fn judge_verdict(j: &Judge, expected: &str) -> bool {
    let n = {
        let mut m = j.calls.lock().unwrap();
        let c = m.entry(expected.to_owned()).or_default();
        *c += 1;
        *c - 1
    };
    if expected.contains("ALWAYS_FAIL") {
        false
    } else if expected.contains("REGRESS") {
        n % 2 == 0
    } else if expected.contains("FIXED") {
        n % 2 == 1
    } else {
        true
    }
}

async fn chat(
    axum::extract::State(j): axum::extract::State<Arc<Judge>>,
    axum::Json(body): axum::Json<Value>,
) -> axum::Json<Value> {
    let system = body["messages"][0]["content"].as_str().unwrap_or("");
    let content = if system.contains("strict grader") {
        // The chat judge prompt (openai_judge_request): `Expected:` between `Question:` and `Response:`.
        let user = body["messages"][1]["content"].as_str().unwrap_or("");
        let expected = user
            .split("Expected:\n")
            .nth(1)
            .and_then(|s| s.split("\n\nResponse:\n").next())
            .unwrap_or("");
        if judge_verdict(&j, expected) {
            r#"{"choice":"yes","confidence":0.9}"#
        } else {
            r#"{"choice":"no","confidence":0.9}"#
        }
    } else {
        QUALIFIED
    };
    axum::Json(json!({
        "choices": [{"message": {"role": "assistant", "content": content}}],
        "usage": {"prompt_tokens": 9, "completion_tokens": 5},
    }))
}

async fn systemone(
    axum::extract::State(j): axum::extract::State<Arc<Judge>>,
    axum::Json(body): axum::Json<Value>,
) -> axum::Json<Value> {
    let expected = body["state"]["expected"].as_str().unwrap_or("").to_owned();
    let yes = judge_verdict(&j, &expected);
    // the judge asks `same_answer`; the job's gate points (P1) ask their library questions of the same endpoint, and
    // a reply that leaves one unanswered fails the point (the closed ones hand the turn over). Answer each as
    // "nothing fires": a noul false, a choice's first option, a score of the lowest level.
    let mut answers = serde_json::Map::new();
    for (key, q) in body["questions"].as_object().into_iter().flatten() {
        let a = match (key.as_str(), q["type"].as_str()) {
            ("same_answer", _) => {
                json!({"choice": if yes { "yes" } else { "no" }, "confidence": 0.9})
            }
            (_, Some("noul")) => json!({"noul": false}),
            (_, Some("score")) => json!({"score": 0, "confidence": 1.0}),
            _ => {
                let first = q["criteria"]
                    .as_object()
                    .and_then(|c| c.keys().next().cloned())
                    .unwrap_or_default();
                json!({"choice": first, "confidence": 1.0})
            }
        };
        answers.insert(key.clone(), a);
    }
    axum::Json(json!({
        "model": "jev-test",
        "answers": answers,
        "usage": {"input_tokens": 11, "output_tokens": 3},
    }))
}

async fn fake() -> String {
    let app = axum::Router::new()
        .route("/v1/chat/completions", axum::routing::post(chat))
        .route("/v1/systemone", axum::routing::post(systemone))
        .with_state(Arc::new(Judge::default()));
    let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = l.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(l, app).await.unwrap() });
    format!("http://{addr}")
}

struct Fx {
    e: TestEnv,
    f: ContractJob,
    designer: String,
    observer: String,
    /// Activities of the job's journey, in order.
    activities: Vec<(String, String)>,
}

#[derive(Clone, Copy)]
enum JudgeMode {
    Systemone,
    OpenAiChat,
    Missing,
}

async fn setup() -> Fx {
    let base = fake().await;
    setup_with_base(base, Uuid::new_v4(), JudgeMode::Systemone).await
}

async fn setup_with_base(base: String, tenant: Uuid, mode: JudgeMode) -> Fx {
    let e = common::env_with(common::services::with_keys).await;
    let t = crate::b8::support::content(&e).await;
    let f = design_contract::new_job_for_on(&e, tenant, t).await;
    crate::b8::support::route_content_ops(&e, &f).await;
    common::services::llm_small(&e, tenant, &base, "m", "sk-llm").await;
    match mode {
        JudgeMode::Systemone => {
            common::services::decision_model(&e, tenant, &base, "jev-test", TOKEN).await;
        }
        JudgeMode::OpenAiChat => {
            common::services::put(
                &e,
                tenant,
                "decision_model",
                Some("acme"),
                "openai_chat",
                &format!("{base}/v1"),
                "tier-flash",
                "tenant-judge-token",
            )
            .await;
        }
        JudgeMode::Missing => {}
    }
    insert_user(&e.owner, DESIGNER, tenant, "job_designer").await;
    insert_user(&e.owner, "u-dv-observer", tenant, "").await;
    // the stub instance answers `order.read` for the qualified order-status request
    platform::stub_shop(&e, tenant, agent_api::runtime::routes::DEMO_STUB_INSTANCE).await;
    // `stub_shop` writes no route rows: the probes run in the Test env, where `order.read` goes to that instance
    sqlx::query(
        "INSERT INTO operation_route (tenant_id, job_id, object, verb, variant, env, target_kind, instance_id, \
                                      updated_by) \
         VALUES ($1, $2, 'order', 'read', '*', 'test', 'instance', $3, 'test') \
         ON CONFLICT (tenant_id, job_id, object, verb, variant, env) \
         DO UPDATE SET target_kind = 'instance', instance_id = EXCLUDED.instance_id",
    )
    .bind(tenant)
    .bind(f.job.job_id)
    .bind(agent_api::runtime::routes::DEMO_STUB_INSTANCE)
    .execute(&e.owner)
    .await
    .unwrap();
    let mut x = Fx {
        e,
        f,
        designer: person(DESIGNER, &[]),
        observer: person("u-dv-observer", &[]),
        activities: Vec::new(),
    };
    let (s, b) = send(&x.e.app, get(&uri(&x, "journey"), Some(&x.designer))).await;
    assert_eq!(s, StatusCode::OK, "{b}");
    x.activities = b["activities"]
        .as_array()
        .unwrap()
        .iter()
        .map(|a| {
            (
                a["key"].as_str().unwrap().to_owned(),
                a["label"].as_str().unwrap().to_owned(),
            )
        })
        .collect();
    assert!(x.activities.len() >= 3, "{:?}", x.activities);
    x
}

fn uri(x: &Fx, tail: &str) -> String {
    format!("/api/jobs/{}/{tail}", x.f.job.job_key)
}

async fn call(x: &Fx, method: &str, tail: &str, tok: &str, body: Value) -> (StatusCode, Value) {
    send(
        &x.e.app,
        common::json(method, &uri(x, tail), Some(tok), body),
    )
    .await
}

async fn draft(x: &Fx) -> Value {
    let (s, b) = send(
        &x.e.app,
        get(&uri(x, "validation/draft"), Some(&x.observer)),
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{b}");
    b
}

async fn run(x: &Fx) -> (StatusCode, Value) {
    call(x, "POST", "validation/draft/run", &x.designer, json!({})).await
}

fn scenario(id: &str, expected: &str, place: Option<&str>) -> Value {
    let mut s = json!({
        "id": id, "style": "plain", "phrasing": "Where is my order RET-01?", "expected": expected,
        "cites": [],
    });
    if let Some(p) = place {
        s["place"] = json!(p);
    }
    s
}

/// Give the activity `key` a `use_case_card` with `scenarios` in the job's pinned department layer: a new tag of
/// the family (tags are immutable) that the job is re-pinned to.
async fn add_cards(x: &Fx, cards: &[(&str, Vec<Value>)]) {
    if cards.is_empty() {
        // no seeded cards exist any more: nothing to clear, nothing to tag (a tag with no new row is refused)
        return;
    }
    let pins: Value = sqlx::query_scalar("SELECT pins FROM jobs WHERE id = $1")
        .bind(x.f.job.job_id)
        .fetch_one(&x.e.owner)
        .await
        .unwrap();
    let mut pins: Vec<TemplatePin> = serde_json::from_value(pins).unwrap();
    let dept = pins
        .iter()
        .find(|p| p.layer.starts_with("industry_dept/"))
        .expect("the job pins a department layer");
    let family = dept.layer.clone();
    let actor = Actor::system("service:agent-api-b8-t13-test");
    let mut tx = begin_platform(&x.e.state.db).await.unwrap();
    // seed v8 ships Demo Retail's use_case_cards (3 scenarios each) in this family: the fixture's cards REPLACE
    // them, so a card the test does not name is tombstoned and the draft holds exactly the scenarios given
    let seeded: Vec<(String, String)> = rows::family_head_rows(&mut tx, &family)
        .await
        .unwrap()
        .into_iter()
        .filter(|r| r.kind == Kind::UseCaseCard.as_str() && r.op != Op::Tombstone.as_str())
        .map(|r| (r.layer_key, r.key))
        .collect();
    for (layer, key) in seeded {
        if cards.iter().any(|(k, _)| *k == key) {
            continue;
        }
        rows::write_revision(
            &mut tx,
            &actor,
            &layer,
            Kind::UseCaseCard,
            &key,
            Op::Tombstone,
            json!({}),
            "b8-t13-author",
        )
        .await
        .unwrap_or_else(|e| panic!("clear card {key}: {e:?}"));
    }
    for (key, scenarios) in cards {
        rows::write_revision(
            &mut tx,
            &actor,
            &family,
            Kind::UseCaseCard,
            key,
            Op::Add,
            json!({"summary": "a card", "scenarios": scenarios}),
            "b8-t13-author",
        )
        .await
        .unwrap_or_else(|e| panic!("card {key}: {e:?}"));
    }
    let tag = tags::tag_family(
        &mut tx,
        &actor,
        &family,
        "t13 cards",
        "b8-t13-author",
        &NoHooks,
        false,
    )
    .await
    .expect("tag the family");
    tx.commit().await.unwrap();
    // re-pin to the new tag's own stack (base, the selected industry and department, and its base_dept if it
    // exists); pins the new stack does not name are kept.
    // The family is no `job_template_tag` (the job family specialises the department), so the cut is read from the
    // tag itself: its stack plus the family at the new version
    let mut cut: Vec<TemplatePin> = serde_json::from_value(tag.stack.clone()).unwrap();
    cut.push(TemplatePin {
        layer: family.clone(),
        version: tag.version,
    });
    pins.retain(|p| !cut.iter().any(|n| n.layer == p.layer));
    pins.extend(cut);
    sqlx::query("UPDATE jobs SET pins = $2 WHERE id = $1")
        .bind(x.f.job.job_id)
        .bind(serde_json::to_value(&pins).unwrap())
        .execute(&x.e.owner)
        .await
        .unwrap();
}

async fn usage_count(x: &Fx, use_: &str) -> i64 {
    sqlx::query_scalar(
        "SELECT count(*) FROM usage_event WHERE job_id = $1 AND source = 'validation' AND use = $2",
    )
    .bind(x.f.job.job_id)
    .bind(use_)
    .fetch_one(&x.e.owner)
    .await
    .unwrap()
}

fn ids(v: &Value) -> Vec<String> {
    v["scenarios"]
        .as_array()
        .unwrap()
        .iter()
        .map(|s| s["id"].as_str().unwrap().to_owned())
        .collect()
}

#[tokio::test]
async fn scenarios_come_from_cards() {
    let x = setup().await;
    let a = x.activities[0].0.clone();
    // no card is authored yet: the draft holds no scenarios
    assert!(draft(&x).await["scenarios"].as_array().unwrap().is_empty());
    add_cards(
        &x,
        &[(
            &a,
            vec![
                scenario("s1", "gives the order status", Some(PLACE)),
                scenario("s2", "gives the order status again", None),
            ],
        )],
    )
    .await;
    let v = draft(&x).await;
    assert_eq!(ids(&v), [format!("{a}/s1"), format!("{a}/s2")]);
    let s = &v["scenarios"][0];
    assert_eq!(s["activity"], a.as_str());
    assert_eq!(s["activity_label"], x.activities[0].1.as_str());
    assert_eq!(s["place"], PLACE);
    assert_eq!(s["phrasing"], "Where is my order RET-01?");
    assert_eq!(v["scenarios"][1]["place"], Value::Null);
    assert_eq!(v["state"], "never");
    assert_eq!(v["runs"], json!([]));
    assert_eq!(v["impacts"], json!([]));
    assert_eq!(v["current"]["changes"], 0);
    // an observer reads; running needs job_designer
    let (st, b) = call(&x, "POST", "validation/draft/run", &x.observer, json!({})).await;
    assert_eq!(st, StatusCode::FORBIDDEN, "{b}");
    assert_eq!(b["error"]["missing_role"], "job_designer", "{b}");
    // no card, no run
    let y = setup().await;
    add_cards(&y, &[]).await;
    let (st, b) = run(&y).await;
    assert_eq!(st, StatusCode::CONFLICT, "{b}");
    assert_eq!(b["error"]["code"], "no_scenarios", "{b}");
}

#[tokio::test]
async fn tenant_card_override_changes_scenarios() {
    let x = setup().await;
    let (a, b) = (x.activities[0].0.clone(), x.activities[1].0.clone());
    add_cards(
        &x,
        &[
            (
                &a,
                vec![scenario("s1", "ok", None), scenario("s2", "ok", None)],
            ),
            (&b, vec![scenario("s1", "ok", None)]),
        ],
    )
    .await;
    assert_eq!(ids(&draft(&x).await).len(), 3);
    // relabelling an activity is what its scenarios are listed under
    let (st, body) = call(
        &x,
        "PUT",
        &format!("refinements/journey/labels/{b}"),
        &x.designer,
        json!({"label": "Renamed by the tenant"}),
    )
    .await;
    assert_eq!(st, StatusCode::OK, "{body}");
    let v = draft(&x).await;
    let sb = v["scenarios"]
        .as_array()
        .unwrap()
        .iter()
        .find(|s| s["activity"] == b.as_str())
        .unwrap();
    assert_eq!(sb["activity_label"], "Renamed by the tenant");
    // hiding an activity takes its scenarios out of the test
    let mut hidden = None;
    for key in [&a, &b] {
        let (st, body) = call(
            &x,
            "POST",
            "refinements/journey/hide",
            &x.designer,
            json!({"key": key}),
        )
        .await;
        if st == StatusCode::OK {
            hidden = Some(key.clone());
            break;
        }
        assert_eq!(st, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    }
    let hidden = hidden.expect("one of the two activities can be hidden");
    let left = ids(&draft(&x).await);
    assert!(
        left.iter().all(|i| !i.starts_with(&format!("{hidden}/"))),
        "{left:?}"
    );
    assert!(left.len() < 3, "{left:?}");
}

#[tokio::test]
async fn run_probes_each_scenario_and_meters() {
    let x = setup().await;
    // the order-status activity: its space's procedure answers "Your order is …" through the fake model (v8)
    let a = x
        .activities
        .iter()
        .map(|(k, _)| k.clone())
        .find(|k| k == "delivery:where_is_my_order")
        .unwrap_or_else(|| x.activities[0].0.clone());
    add_cards(
        &x,
        &[(
            &a,
            vec![
                scenario("s1", "gives the status", None),
                scenario("s2", "gives it again", None),
            ],
        )],
    )
    .await;
    let rel = design_contract::publish(&x.e, &x.f).await;
    let (st, v) = run(&x).await;
    assert_eq!(st, StatusCode::OK, "{v}");
    assert_eq!(v["state"], "current", "{v}");
    let r = &v["runs"][0];
    assert_eq!(r["id"], "tr-1");
    assert_eq!(r["env"], "test");
    assert_eq!(r["base_release"], rel.as_str());
    assert_eq!(r["results"].as_array().unwrap().len(), 2);
    assert_eq!(r["summary"]["total"], 2);
    assert_eq!(r["summary"]["pass"], 2);
    assert_eq!(r["summary"]["regressions"], 0);
    let res = &r["results"][0];
    assert_eq!(
        (res["live"].as_str(), res["draft"].as_str()),
        (Some("pass"), Some("pass"))
    );
    assert!(
        res["reply_draft"]
            .as_str()
            .unwrap()
            .starts_with("Your order is "),
        "{res}"
    );
    // 2 scenarios x (live + draft): four probes (one qualify call each) and four judge calls, all metered
    assert_eq!(usage_count(&x, "judge").await, 4);
    assert_eq!(usage_count(&x, "qualify").await, 4);
    let audit: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM audit_event WHERE tenant_id = $1 AND action = 'validation.draft_run'",
    )
    .bind(x.f.tenant)
    .fetch_one(&x.e.owner)
    .await
    .unwrap();
    assert_eq!(audit, 1);
    // a draft change after the run makes the run stale and names the change
    design_contract::tracked_set(
        &x.e,
        &x.f,
        "setting",
        &[("key".to_string(), json!("actor"))].into_iter().collect(),
        Some(json!({"value": "Lumen care", "base_hash": "sha256:b"})),
    )
    .await;
    let v = draft(&x).await;
    assert_eq!(v["state"], "stale", "{v}");
    assert_eq!(v["changed_since"].as_array().unwrap().len(), 1, "{v}");
    assert_eq!(v["impacts"][0]["untested"], true);
    // and a second run is tr-2
    let (st, v) = run(&x).await;
    assert_eq!(st, StatusCode::OK, "{v}");
    assert_eq!(v["runs"][0]["id"], "tr-2");
    assert_eq!(v["state"], "current");
}

#[tokio::test]
async fn failing_scenario_names_its_place() {
    let x = setup().await;
    let a = x.activities[0].0.clone();
    add_cards(
        &x,
        &[(
            &a,
            vec![
                scenario("s1", "REGRESS the status", Some(PLACE)),
                scenario("s2", "FIXED the status", Some(PLACE)),
                scenario("s3", "ALWAYS_FAIL the status", Some(PLACE)),
            ],
        )],
    )
    .await;
    design_contract::publish(&x.e, &x.f).await;
    design_contract::tracked_set(
        &x.e,
        &x.f,
        "setting",
        &[("key".to_string(), json!("actor"))].into_iter().collect(),
        Some(json!({"value": "Lumen care", "base_hash": "sha256:b"})),
    )
    .await;
    let (st, v) = run(&x).await;
    assert_eq!(st, StatusCode::OK, "{v}");
    let r = &v["runs"][0];
    let by = |id: &str| {
        r["results"]
            .as_array()
            .unwrap()
            .iter()
            .find(|x| x["scenario"] == format!("{a}/{id}"))
            .unwrap()
            .clone()
    };
    let (s1, s2, s3) = (by("s1"), by("s2"), by("s3"));
    assert_eq!(s1["diff"], "regression");
    assert_eq!(s1["cause"]["key"], PLACE, "{s1}");
    assert_eq!(s2["diff"], "fixed");
    assert_eq!(s2["cause"]["key"], PLACE, "{s2}");
    assert_eq!(
        (s3["diff"].as_str(), s3["draft"].as_str()),
        (Some("same"), Some("fail"))
    );
    assert_eq!(s3["cause"], Value::Null);
    let sum = &r["summary"];
    assert_eq!(
        (
            sum["pass"].as_u64(),
            sum["fail"].as_u64(),
            sum["regressions"].as_u64(),
            sum["fixed"].as_u64(),
            sum["live_pass"].as_u64()
        ),
        (Some(1), Some(2), Some(1), Some(1), Some(1))
    );
    // the change row says what the run found at its place
    let i = &v["impacts"][0];
    assert_eq!(i["key"], PLACE);
    assert_eq!(
        (
            i["covered"].as_u64(),
            i["fixed"].as_u64(),
            i["regressions"].as_u64()
        ),
        (Some(3), Some(1), Some(1))
    );
    assert_eq!(i["untested"], false);
}

#[tokio::test]
async fn other_tenant_404() {
    let x = setup().await;
    let a = x.activities[0].0.clone();
    add_cards(&x, &[(&a, vec![scenario("s1", "ok", None)])]).await;
    design_contract::publish(&x.e, &x.f).await;
    let (st, v) = run(&x).await;
    assert_eq!(st, StatusCode::OK, "{v}");
    // another tenant's member, on the same job key: its own job, so none of this tenant's scenarios or runs
    let g = design_contract::new_job(&x.e).await;
    insert_user(&x.e.owner, "u-dv-other", g.tenant, "job_designer").await;
    let other = person("u-dv-other", &[]);
    let path = |tail: &str| format!("/api/jobs/{}/{tail}", g.job.job_key);
    let (st, b) = send(&x.e.app, get(&path("validation/draft"), Some(&other))).await;
    assert_eq!(st, StatusCode::OK, "{b}");
    // its own job pins the seeded cards, never this tenant's replaced one ("ok")
    assert!(b["runs"].as_array().unwrap().is_empty(), "{b}");
    assert!(
        b["scenarios"]
            .as_array()
            .unwrap()
            .iter()
            .all(|s| s["expected"] != "ok"),
        "{b}"
    );
    // a job that is not the member's tenant's at all
    let (st, b) = send(
        &x.e.app,
        get("/api/jobs/no_such_job/validation/draft", Some(&other)),
    )
    .await;
    assert_eq!(st, StatusCode::NOT_FOUND, "{b}");
    let mut tx = agent_api::tenancy::begin_scoped(&x.e.state.db, g.tenant)
        .await
        .unwrap();
    let n: i64 = sqlx::query_scalar("SELECT count(*) FROM draft_test_run")
        .fetch_one(&mut *tx)
        .await
        .unwrap();
    assert_eq!(n, 0);
}

/// F-55: a test-chat exchange saved through `POST /validation/scenarios` lands on the job's draft card of the
/// activity, and J17's compiled list shows it after the platform's scenarios with no text in the audit.
#[tokio::test]
async fn a_scenario_saved_from_the_chat_is_compiled_after_the_platforms() {
    let x = setup().await;
    let a = x.activities[0].0.clone();
    add_cards(
        &x,
        &[(&a, vec![scenario("s1", "gives the order status", None)])],
    )
    .await;
    // a designer saves the exchange on the activity: id chat-1, style defaulting to plain
    let (st, v) = call(
        &x,
        "POST",
        "validation/scenarios",
        &x.designer,
        json!({"activity": a.as_str(), "phrasing": "where is my parcel", "expected": "gives the order status"}),
    )
    .await;
    assert_eq!(st, StatusCode::CREATED, "{v}");
    assert_eq!(v["id"], "chat-1", "{v}");
    assert_eq!(v["activity"], a.as_str(), "{v}");
    assert_eq!(v["scenarios"], 1, "{v}");
    // J17 compiles it after the platform's scenario, with the exchange's text
    let d = draft(&x).await;
    assert_eq!(ids(&d), [format!("{a}/s1"), format!("{a}/chat-1")], "{d}");
    let saved = d["scenarios"]
        .as_array()
        .unwrap()
        .iter()
        .find(|s| s["id"] == json!(format!("{a}/chat-1")))
        .expect("the saved scenario")
        .clone();
    assert_eq!(saved["phrasing"], "where is my parcel");
    assert_eq!(saved["expected"], "gives the order status");
    assert_eq!(saved["style"], "plain");
    // the next save takes the next id and its style
    let (st, v) = call(
        &x,
        "POST",
        "validation/scenarios",
        &x.designer,
        json!({"activity": a.as_str(), "phrasing": "and now?", "expected": "gives it again", "style": "indirect"}),
    )
    .await;
    assert_eq!(st, StatusCode::CREATED, "{v}");
    assert_eq!(v["id"], "chat-2", "{v}");
    assert_eq!(v["scenarios"], 2, "{v}");
    // refusals: an activity no layer gives is 404; empty text or an unknown style is 422
    let (st, v) = call(
        &x,
        "POST",
        "validation/scenarios",
        &x.designer,
        json!({"activity": "support:no_such", "phrasing": "x", "expected": "y"}),
    )
    .await;
    assert_eq!(st, StatusCode::NOT_FOUND, "{v}");
    assert_eq!(v["error"]["code"], "activity_not_found", "{v}");
    let (st, v) = call(
        &x,
        "POST",
        "validation/scenarios",
        &x.designer,
        json!({"activity": a.as_str(), "phrasing": "  ", "expected": "y"}),
    )
    .await;
    assert_eq!(st, StatusCode::UNPROCESSABLE_ENTITY, "{v}");
    assert_eq!(v["error"]["code"], "invalid_scenario", "{v}");
    let (st, v) = call(
        &x,
        "POST",
        "validation/scenarios",
        &x.designer,
        json!({"activity": a.as_str(), "phrasing": "x", "expected": "y", "style": "loud"}),
    )
    .await;
    assert_eq!(st, StatusCode::UNPROCESSABLE_ENTITY, "{v}");
    assert_eq!(v["error"]["code"], "invalid_scenario", "{v}");
    // saving needs job_designer
    let (st, v) = call(
        &x,
        "POST",
        "validation/scenarios",
        &x.observer,
        json!({"activity": a.as_str(), "phrasing": "x", "expected": "y"}),
    )
    .await;
    assert_eq!(st, StatusCode::FORBIDDEN, "{v}");
    assert_eq!(v["error"]["missing_role"], "job_designer", "{v}");
    // a hidden activity takes no scenarios
    let mut hidden = false;
    for (key, _) in &x.activities {
        let (st, _) = call(
            &x,
            "POST",
            "refinements/journey/hide",
            &x.designer,
            json!({"key": key}),
        )
        .await;
        if st != StatusCode::OK {
            continue;
        }
        let (st, v) = call(
            &x,
            "POST",
            "validation/scenarios",
            &x.designer,
            json!({"activity": key, "phrasing": "x", "expected": "y"}),
        )
        .await;
        assert_eq!(st, StatusCode::CONFLICT, "{v}");
        assert_eq!(v["error"]["code"], "activity_hidden", "{v}");
        hidden = true;
        break;
    }
    assert!(hidden, "one activity of the job can be hidden");
    // the audit carries ids and counts, never the exchange's text
    let details: Value = sqlx::query_scalar(
        "SELECT details FROM audit_event WHERE action = 'validation.scenario_add' AND job = $1 \
          ORDER BY id LIMIT 1",
    )
    .bind(x.f.job.job_key.clone())
    .fetch_one(&x.e.owner)
    .await
    .unwrap();
    assert_eq!(details["activity"], a.as_str(), "{details}");
    assert_eq!(details["scenario"], "chat-1", "{details}");
    assert_eq!(details["scenarios"], 1, "{details}");
    let text = details.to_string();
    assert!(!text.contains("where is my parcel"), "{text}");
    assert!(!text.contains("gives the order status"), "{text}");
}

/// F-55: a scenario the job added can be edited and removed; platform scenarios stay read-only; the audit carries
/// ids, changed fields and counts only, never the scenario text.
#[tokio::test]
async fn a_saved_scenario_can_be_edited_and_removed_but_a_platform_one_is_not() {
    let x = setup().await;
    let a = x.activities[0].0.clone();
    add_cards(
        &x,
        &[(&a, vec![scenario("s1", "gives the order status", None)])],
    )
    .await;
    for (phrasing, expected) in [
        ("where is my parcel", "gives the order status"),
        ("and now?", "gives it again"),
    ] {
        let (st, v) = call(
            &x,
            "POST",
            "validation/scenarios",
            &x.designer,
            json!({"activity": a.as_str(), "phrasing": phrasing, "expected": expected}),
        )
        .await;
        assert_eq!(st, StatusCode::CREATED, "{v}");
    }
    // edit chat-1 in place: the id and order stay, the text and style change
    let path = format!("validation/scenarios/{a}/chat-1");
    let (st, v) = call(
        &x,
        "PATCH",
        &path,
        &x.designer,
        json!({"phrasing": "  where is my parcel now?  ", "expected": "gives the status", "style": "nl"}),
    )
    .await;
    assert_eq!(st, StatusCode::OK, "{v}");
    assert_eq!(v["id"], "chat-1", "{v}");
    assert_eq!(v["scenarios"], 2, "{v}");
    let d = draft(&x).await;
    assert_eq!(
        ids(&d),
        [
            format!("{a}/s1"),
            format!("{a}/chat-1"),
            format!("{a}/chat-2")
        ]
    );
    let edited = d["scenarios"]
        .as_array()
        .unwrap()
        .iter()
        .find(|s| s["id"] == json!(format!("{a}/chat-1")))
        .expect("chat-1 is still compiled")
        .clone();
    assert_eq!(edited["phrasing"], "where is my parcel now?");
    assert_eq!(edited["expected"], "gives the status");
    assert_eq!(edited["style"], "nl");
    // refusals: empty patch, empty text, unknown style, a platform scenario id, a missing id
    let (st, v) = call(&x, "PATCH", &path, &x.designer, json!({})).await;
    assert_eq!(st, StatusCode::UNPROCESSABLE_ENTITY, "{v}");
    assert_eq!(v["error"]["code"], "invalid_scenario", "{v}");
    let (st, v) = call(&x, "PATCH", &path, &x.designer, json!({"phrasing": "  "})).await;
    assert_eq!(st, StatusCode::UNPROCESSABLE_ENTITY, "{v}");
    assert_eq!(v["error"]["code"], "invalid_scenario", "{v}");
    let (st, v) = call(&x, "PATCH", &path, &x.designer, json!({"style": "loud"})).await;
    assert_eq!(st, StatusCode::UNPROCESSABLE_ENTITY, "{v}");
    assert_eq!(v["error"]["code"], "invalid_scenario", "{v}");
    let (st, v) = call(
        &x,
        "PATCH",
        &format!("validation/scenarios/{a}/s1"),
        &x.designer,
        json!({"phrasing": "changed"}),
    )
    .await;
    assert_eq!(st, StatusCode::NOT_FOUND, "{v}");
    assert_eq!(v["error"]["code"], "scenario_not_found", "{v}");
    let (st, v) = call(
        &x,
        "PATCH",
        &format!("validation/scenarios/{a}/chat-9"),
        &x.designer,
        json!({"phrasing": "changed"}),
    )
    .await;
    assert_eq!(st, StatusCode::NOT_FOUND, "{v}");
    assert_eq!(v["error"]["code"], "scenario_not_found", "{v}");
    // only a job_designer may remove one
    let (st, v) = call(&x, "DELETE", &path, &x.observer, json!({})).await;
    assert_eq!(st, StatusCode::FORBIDDEN, "{v}");
    assert_eq!(v["error"]["missing_role"], "job_designer", "{v}");
    // delete chat-2: only that addition goes; the platform scenario stays
    let (st, v) = call(
        &x,
        "DELETE",
        &format!("validation/scenarios/{a}/chat-2"),
        &x.designer,
        json!({}),
    )
    .await;
    assert_eq!(st, StatusCode::NO_CONTENT, "{v}");
    let d = draft(&x).await;
    assert_eq!(ids(&d), [format!("{a}/s1"), format!("{a}/chat-1")]);
    let (st, v) = call(
        &x,
        "DELETE",
        &format!("validation/scenarios/{a}/chat-2"),
        &x.designer,
        json!({}),
    )
    .await;
    assert_eq!(st, StatusCode::NOT_FOUND, "{v}");
    assert_eq!(v["error"]["code"], "scenario_not_found", "{v}");
    // a platform scenario is not deletable
    let (st, v) = call(
        &x,
        "DELETE",
        &format!("validation/scenarios/{a}/s1"),
        &x.designer,
        json!({}),
    )
    .await;
    assert_eq!(st, StatusCode::NOT_FOUND, "{v}");
    assert_eq!(v["error"]["code"], "scenario_not_found", "{v}");
    let (st, v) = call(&x, "DELETE", &path, &x.designer, json!({})).await;
    assert_eq!(st, StatusCode::NO_CONTENT, "{v}");
    let d = draft(&x).await;
    assert_eq!(ids(&d), [format!("{a}/s1")]);
    // the audit carries ids, changed fields and counts, never the scenario text
    let details: Value = sqlx::query_scalar(
        "SELECT details FROM audit_event WHERE action = 'validation.scenario_update' AND job = $1 \
          ORDER BY id LIMIT 1",
    )
    .bind(x.f.job.job_key.clone())
    .fetch_one(&x.e.owner)
    .await
    .unwrap();
    assert_eq!(details["scenario"], "chat-1", "{details}");
    assert_eq!(details["fields"], json!(["phrasing", "expected", "style"]));
    let del: Value = sqlx::query_scalar(
        "SELECT details FROM audit_event WHERE action = 'validation.scenario_delete' AND job = $1 \
          ORDER BY id LIMIT 1",
    )
    .bind(x.f.job.job_key.clone())
    .fetch_one(&x.e.owner)
    .await
    .unwrap();
    assert_eq!(del["activity"], a.as_str(), "{del}");
    assert_eq!(del["scenario"], "chat-2", "{del}");
    assert_eq!(del["scenarios"], 1, "{del}");
    for text in [details.to_string(), del.to_string()] {
        assert!(!text.contains("where is my parcel"), "{text}");
        assert!(!text.contains("gives the status"), "{text}");
    }
}

// ---- draft validation judge on the tenant's BYO `decision_model` service -------------------------------------------

#[derive(Default)]
struct Recorder {
    judge_chat: Mutex<Vec<(axum::http::HeaderMap, Value)>>,
    laya_judge: Mutex<Vec<(axum::http::HeaderMap, Value)>>,
}

async fn recording_chat(
    axum::extract::State(r): axum::extract::State<Arc<Recorder>>,
    headers: axum::http::HeaderMap,
    axum::Json(body): axum::Json<Value>,
) -> axum::Json<Value> {
    let is_judge = body["messages"][0]["content"]
        .as_str()
        .is_some_and(|s| s.contains("strict grader"));
    let content = if is_judge {
        r.judge_chat.lock().unwrap().push((headers, body));
        r#"{"choice":"yes","confidence":0.9}"#
    } else {
        QUALIFIED
    };
    axum::Json(json!({
        "choices": [{"message": {"role": "assistant", "content": content}}],
        "usage": {"prompt_tokens": 9, "completion_tokens": 5},
    }))
}

async fn recording_systemone(
    axum::extract::State(r): axum::extract::State<Arc<Recorder>>,
    headers: axum::http::HeaderMap,
    axum::Json(body): axum::Json<Value>,
) -> axum::Json<Value> {
    if body["questions"]["same_answer"].is_object() {
        r.laya_judge.lock().unwrap().push((headers, body.clone()));
    }
    let expected = body["state"]["expected"].as_str().unwrap_or("");
    let yes = !expected.contains("ALWAYS_FAIL");
    let mut answers = serde_json::Map::new();
    for (key, q) in body["questions"].as_object().into_iter().flatten() {
        let a = match (key.as_str(), q["type"].as_str()) {
            ("same_answer", _) => {
                json!({"choice": if yes { "yes" } else { "no" }, "confidence": 0.9})
            }
            (_, Some("noul")) => json!({"noul": false}),
            (_, Some("score")) => json!({"score": 0, "confidence": 1.0}),
            _ => {
                let first = q["criteria"]
                    .as_object()
                    .and_then(|c| c.keys().next().cloned())
                    .unwrap_or_default();
                json!({"choice": first, "confidence": 1.0})
            }
        };
        answers.insert(key.clone(), a);
    }
    axum::Json(json!({
        "model": "jev-test",
        "answers": answers,
        "usage": {"input_tokens": 11, "output_tokens": 3},
    }))
}

async fn recording_fake() -> (String, Arc<Recorder>) {
    let rec = Arc::new(Recorder::default());
    let app = axum::Router::new()
        .route("/v1/chat/completions", axum::routing::post(recording_chat))
        .route("/v1/systemone", axum::routing::post(recording_systemone))
        .with_state(rec.clone());
    let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = l.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(l, app).await.unwrap() });
    (format!("http://{addr}"), rec)
}

fn order_activity(x: &Fx) -> String {
    x.activities
        .iter()
        .map(|(k, _)| k.clone())
        .find(|k| k == "delivery:where_is_my_order")
        .unwrap_or_else(|| x.activities[0].0.clone())
}

#[tokio::test]
async fn openai_chat_decision_model_judges_draft_validation_without_laya() {
    let (base, rec) = recording_fake().await;
    let x = setup_with_base(base, Uuid::new_v4(), JudgeMode::OpenAiChat).await;
    let a = order_activity(&x);
    add_cards(
        &x,
        &[(&a, vec![scenario("s1", "gives the order status", None)])],
    )
    .await;
    design_contract::publish(&x.e, &x.f).await;
    let (st, v) = run(&x).await;
    assert_eq!(st, StatusCode::OK, "{v}");
    assert_eq!(v["runs"][0]["summary"]["pass"], 1, "{v}");
    assert_eq!(usage_count(&x, "judge").await, 2);
    let calls = rec.judge_chat.lock().unwrap();
    assert_eq!(calls.len(), 2, "one judge call per side (live, draft)");
    for (headers, body) in calls.iter() {
        assert_eq!(body["model"], json!("tier-flash"));
        assert_eq!(body["temperature"], json!(0));
        assert_eq!(body["response_format"], json!({"type": "json_object"}));
        assert!(body.get("chat_template_kwargs").is_none());
        assert_eq!(body["messages"][0]["role"], json!("system"));
        assert!(
            body["messages"][0]["content"]
                .as_str()
                .unwrap()
                .contains("what a correct reply does")
        );
        let hdr = |k: &str| {
            headers
                .get(k)
                .and_then(|v| v.to_str().ok())
                .map(str::to_owned)
        };
        assert_eq!(
            hdr("authorization").as_deref(),
            Some("Bearer tenant-judge-token")
        );
        assert!(
            hdr("x-effective-tenant-id").is_none(),
            "a BYO decision_model never receives platform identity headers"
        );
    }
    assert!(
        rec.laya_judge.lock().unwrap().is_empty(),
        "Laya /v1/systemone is not called for an openai_chat decision_model"
    );
}

#[tokio::test]
async fn systemone_decision_model_prefers_the_llm_small_chat_judge_for_draft_validation() {
    let (base, rec) = recording_fake().await;
    let x = setup_with_base(base, Uuid::new_v4(), JudgeMode::Systemone).await;
    let a = order_activity(&x);
    add_cards(
        &x,
        &[(&a, vec![scenario("s1", "gives the order status", None)])],
    )
    .await;
    design_contract::publish(&x.e, &x.f).await;
    let (st, v) = run(&x).await;
    assert_eq!(st, StatusCode::OK, "{v}");
    assert_eq!(v["runs"][0]["summary"]["pass"], 1, "{v}");
    assert_eq!(usage_count(&x, "judge").await, 2);
    let calls = rec.judge_chat.lock().unwrap();
    assert_eq!(
        calls.len(),
        2,
        "llm_small judges both sides when decision_model is the Laya classifier"
    );
    for (headers, body) in calls.iter() {
        assert_eq!(body["model"], json!("m"));
        let auth = headers
            .get("authorization")
            .and_then(|v| v.to_str().ok())
            .map(str::to_owned);
        assert_eq!(auth.as_deref(), Some("Bearer sk-llm"));
    }
    assert!(
        rec.laya_judge.lock().unwrap().is_empty(),
        "Laya /v1/systemone is only used for gates when llm_small serves the judge"
    );
}

#[tokio::test]
async fn draft_validation_without_decision_model_is_unconfigured() {
    let base = fake().await;
    let x = setup_with_base(base, Uuid::new_v4(), JudgeMode::Missing).await;
    let a = order_activity(&x);
    add_cards(
        &x,
        &[(&a, vec![scenario("s1", "gives the order status", None)])],
    )
    .await;
    design_contract::publish(&x.e, &x.f).await;
    let (st, v) = run(&x).await;
    assert_eq!(st, StatusCode::SERVICE_UNAVAILABLE, "{v}");
    assert_eq!(v["error"]["code"], "unconfigured", "{v}");
    assert_eq!(usage_count(&x, "judge").await, 0);
}

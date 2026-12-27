//! B5 T8a — per-job gate on/off (F-17) and customer reply text (F-16): `setGateEnabled`, `setGateCustomerReply`
//! (`routes::job_design::gates`), the `gate_setting` design target (`job_design::targets::gate_settings`, 0146) and
//! the fold (`job_design::gates::library`): a disabled question is a draft (Test skips it, Production still asks it
//! until a release), safety gates are enabled and fail closed by default and the job may turn them off like any
//! other question, the customer text is setting ?? the question's own ?? the care-bus default. Real Postgres 18,
//! through `agent_app`.
use agent_api::design::DesignOf;
use agent_api::job_design::gates::evaluate::{RawAnswer, apply_rule};
use agent_api::job_design::gates::library::{
    self, DEFAULT_BLOCK_REPLY, DEFAULT_HANDOVER_REPLY, DISABLED_REASON,
};
use agent_api::job_design::gates::stats::Stats;
use agent_api::job_design::readiness::{GATES_UNREVIEWED, GatesReadiness};
use agent_api::job_design::types::{EffGateQuestion, GateAction, GateDecision, GateFail, GateRule};
use agent_api::platform::templates;
use agent_api::readiness::{self, AreaKey, AreaStatus, ReadOf, ReadinessContributor};
use agent_api::release::compile::job_key;
use agent_api::runtime::design::RuntimeDesign;
use axum::http::StatusCode;
use serde_json::{Value, json};

use crate::b5::gates::{
    Fx, by_key, call, ledger, ok, plain_noul, questions, refused, safety_choice, safety_gate,
    setup, tenant_question,
};
use crate::common::{self, design_contract, send};

/// The effective questions of design `of` (the fold the runtime reads, T12).
async fn design(x: &Fx, of: DesignOf) -> Vec<EffGateQuestion> {
    let mut c = x.e.owner.acquire().await.unwrap();
    let (bases, rows) = library::of_design(
        &mut c,
        &x.e.state.design,
        x.e.state.compiler.as_ref(),
        &x.f.job_ref(),
        &of,
    )
    .await
    .unwrap();
    library::effective(&bases, &rows, &Stats::default())
}

fn find<'a>(qs: &'a [EffGateQuestion], key: &str) -> &'a EffGateQuestion {
    qs.iter().find(|q| q.key == key).expect("the question")
}

async fn settings_rows(x: &Fx) -> i64 {
    sqlx::query_scalar("SELECT count(*) FROM job_gate_question_setting WHERE job_id = $1")
        .bind(x.f.job.job_id)
        .fetch_one(&x.e.owner)
        .await
        .unwrap()
}

#[tokio::test]
async fn disable_question_is_a_draft_and_not_asked_in_test() {
    let x = setup().await;
    let gate = plain_noul(&x).await;
    let b = ok(call(
        &x,
        "PUT",
        &format!("/gates/{gate}/enabled"),
        json!({"enabled": false}),
    )
    .await);
    assert_eq!(b["enabled"], json!(false));
    assert_eq!(by_key(&questions(&x).await, &gate)["enabled"], json!(false));
    assert_eq!(
        ledger(&x).await,
        [(
            format!("gate-setting:{gate}"),
            "gate_setting".to_string(),
            "J7".to_string(),
            format!("{gate} · turned off")
        )]
    );
    // Test (draft) skips it; Production (live) still asks it
    let draft = design(&x, DesignOf::Draft).await;
    assert_eq!(
        library::skip_reason(find(&draft, &gate)),
        Some(DISABLED_REASON)
    );
    let live = design(&x, DesignOf::Live).await;
    assert!(find(&live, &gate).enabled);
    assert_eq!(library::skip_reason(find(&live, &gate)), None);
}

/// @verify=GATEPOLICY-1: without a job override a safety gate stays enabled and fail closed, and the pure
/// evaluator still hands an unsure fail-closed answer to a person.
#[tokio::test]
async fn gatepolicy_1_safety_gate_defaults_enabled_and_fail_closed() {
    let x = setup().await;
    let gate = safety_gate(&x).await;
    let q = by_key(&questions(&x).await, &gate).clone();
    assert_eq!(q["safety"], json!(true));
    assert_eq!(q["fail"], json!("closed"));
    assert_eq!(q["enabled"], json!(true), "safety defaults to enabled");
    assert_eq!(q["rule_refined"], json!(false));
    assert_eq!(q["threshold_refined"], json!(false));
    assert_eq!(settings_rows(&x).await, 0);
    let draft = design(&x, DesignOf::Draft).await;
    let dq = find(&draft, &gate);
    assert!(dq.enabled);
    assert_eq!(dq.fail, GateFail::Closed);
    assert_eq!(library::skip_reason(dq), None);
    // pure evaluator unchanged: unsure + fail closed still hands over
    let rule: GateRule = serde_json::from_value(json!({
        "fire_when": "gte", "threshold": 0.5, "fire_values": null, "min_confidence": 0.7
    }))
    .unwrap();
    let out = apply_rule(
        &rule,
        &RawAnswer {
            value: "true".into(),
            measure: 0.55,
            confidence: 0.55,
            margin: None,
        },
        GateFail::Closed,
        GateAction::Handover,
    );
    assert_eq!(
        (out.fired, out.unsure, out.action),
        (false, true, Some(GateAction::Handover))
    );
}

/// @verify=GATEPOLICY-2: a job designer can turn a safety gate off for this job (audited draft, ledger row), the
/// runtime fold and design read skip it, live keeps the default until the release publishes the override, and the
/// observer's attempt is refused without writing.
#[tokio::test]
async fn gatepolicy_2_safety_disable_is_a_draft_runtime_fold_audited_and_released() {
    let x = setup().await;
    let gate = safety_gate(&x).await;
    let rest = format!("/gates/{gate}/enabled");
    let (s, b) = send(
        &x.e.app,
        common::json(
            "PUT",
            &format!("/api/jobs/{}{rest}", x.f.job.job_key),
            Some(&x.observer),
            json!({"enabled": false}),
        ),
    )
    .await;
    assert_eq!(s, StatusCode::FORBIDDEN, "{b}");
    assert_eq!(settings_rows(&x).await, 0, "a refused write saves nothing");
    assert!(ledger(&x).await.is_empty());
    let before = draft_change_audits(&x).await;
    let b = ok(call(&x, "PUT", &rest, json!({"enabled": false})).await);
    assert_eq!(b["safety"], json!(true));
    assert_eq!(b["enabled"], json!(false));
    assert_eq!(draft_change_audits(&x).await, before + 1);
    assert_eq!(
        ledger(&x).await,
        [(
            format!("gate-setting:{gate}"),
            "gate_setting".to_string(),
            "J7".to_string(),
            format!("{gate} · turned off")
        )]
    );
    let draft = design(&x, DesignOf::Draft).await;
    let dq = find(&draft, &gate);
    assert!(!dq.enabled);
    assert_eq!(dq.fail, GateFail::Closed);
    assert_eq!(library::skip_reason(dq), Some(DISABLED_REASON));
    // the runtime's own design read honours the job setting for a safety gate too
    let mut tx = x.f.job.begin(&x.e.state.db).await.unwrap();
    let runtime = RuntimeDesign::load(&mut tx, &x.e.state.design, &x.f.job_ref(), &DesignOf::Draft)
        .await
        .unwrap();
    tx.commit().await.unwrap();
    let rg = runtime
        .job_design
        .gates
        .question(&gate)
        .expect("the safety gate");
    assert!(!rg.enabled);
    assert!(
        !runtime
            .job_design
            .gates
            .at(rg.point, None)
            .iter()
            .any(|q| q.key == gate),
        "a disabled safety gate is not asked"
    );
    // live keeps the template default until publish, then honours the override
    let live = design(&x, DesignOf::Live).await;
    assert!(
        find(&live, &gate).enabled,
        "live keeps the default until a release"
    );
    crate::b5::support::publish(&x.e, &x.f).await;
    let live = design(&x, DesignOf::Live).await;
    assert!(!find(&live, &gate).enabled);
    assert_eq!(
        library::skip_reason(find(&live, &gate)),
        Some(DISABLED_REASON)
    );
    refused(
        call(&x, "PUT", "/gates/ZZ9/enabled", json!({"enabled": false})).await,
        StatusCode::NOT_FOUND,
        "gate_not_found",
    );
    // a safety question still takes its own customer text
    let b = ok(call(
        &x,
        "PUT",
        &format!("/gates/{gate}/customer-reply"),
        json!({"text": "A colleague will call you right away."}),
    )
    .await);
    assert_eq!(b["enabled"], json!(false));
}

#[tokio::test]
async fn reenable_to_base_drops_ledger_row() {
    let x = setup().await;
    let gate = plain_noul(&x).await;
    let rest = format!("/gates/{gate}/enabled");
    ok(call(&x, "PUT", &rest, json!({"enabled": false})).await);
    assert_eq!(settings_rows(&x).await, 1);
    let b = ok(call(&x, "PUT", &rest, json!({"enabled": true})).await);
    assert_eq!(b["enabled"], json!(true));
    assert_eq!(
        settings_rows(&x).await,
        0,
        "both fields at the base: no row"
    );
    assert!(ledger(&x).await.is_empty(), "back to live: no ledger row");
}

#[tokio::test]
async fn customer_reply_overrides_library_default() {
    let x = setup().await;
    let gate = plain_noul(&x).await;
    let q = by_key(&questions(&x).await, &gate).clone();
    // the seed's library rows carry no `customer_reply` field
    assert_eq!(q["customer_reply_default"], Value::Null);
    assert_eq!(q["customer_reply"], Value::Null);
    let b = ok(call(
        &x,
        "PUT",
        &format!("/gates/{gate}/customer-reply"),
        json!({"text": "  We will get back to you.  "}),
    )
    .await);
    assert_eq!(b["customer_reply"], json!("We will get back to you."));
    assert_eq!(b["customer_reply_default"], Value::Null);
    assert_eq!(
        ledger(&x).await[0].3,
        format!("{gate} · customer reply set")
    );
    // a tenant question's own text is its default; the setting overrides it
    let mut tq = tenant_question("TQ1");
    tq["customer_reply"] = json!("Own text.");
    let b = ok(call(&x, "POST", "/gates", tq).await);
    assert_eq!(b["customer_reply"], json!("Own text."));
    assert_eq!(b["customer_reply_default"], json!("Own text."));
    let b = ok(call(
        &x,
        "PUT",
        "/gates/TQ1/customer-reply",
        json!({"text": "Setting text."}),
    )
    .await);
    assert_eq!(b["customer_reply"], json!("Setting text."));
    assert_eq!(b["customer_reply_default"], json!("Own text."));
    // saving the question's own text back is no setting
    ok(call(
        &x,
        "PUT",
        "/gates/TQ1/customer-reply",
        json!({"text": "Own text."}),
    )
    .await);
    let n: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM job_gate_question_setting WHERE job_id = $1 AND gate = 'TQ1'",
    )
    .bind(x.f.job.job_id)
    .fetch_one(&x.e.owner)
    .await
    .unwrap();
    assert_eq!(n, 0);
}

#[tokio::test]
async fn null_reply_reverts_to_default() {
    let x = setup().await;
    let gate = plain_noul(&x).await;
    let rest = format!("/gates/{gate}/customer-reply");
    ok(call(&x, "PUT", &rest, json!({"text": "Hold on."})).await);
    let b = ok(call(&x, "PUT", &rest, json!({"text": null})).await);
    assert_eq!(b["customer_reply"], Value::Null);
    assert_eq!(settings_rows(&x).await, 0);
    assert!(ledger(&x).await.is_empty());
    // the setting keeps the other field: off + reply, then reply back → still off
    ok(call(&x, "PUT", &rest, json!({"text": "Hold on."})).await);
    ok(call(
        &x,
        "PUT",
        &format!("/gates/{gate}/enabled"),
        json!({"enabled": false}),
    )
    .await);
    let b = ok(call(&x, "PUT", &rest, json!({"text": null})).await);
    assert_eq!(b["enabled"], json!(false));
    assert_eq!(settings_rows(&x).await, 1);
}

#[tokio::test]
async fn reply_over_500_chars_422_invalid_reply() {
    let x = setup().await;
    let gate = plain_noul(&x).await;
    let rest = format!("/gates/{gate}/customer-reply");
    refused(
        call(&x, "PUT", &rest, json!({"text": "x".repeat(501)})).await,
        StatusCode::UNPROCESSABLE_ENTITY,
        "invalid_reply",
    );
    refused(
        call(&x, "PUT", &rest, json!({"text": "   "})).await,
        StatusCode::UNPROCESSABLE_ENTITY,
        "invalid_reply",
    );
    refused(
        call(&x, "PUT", &rest, json!({"text": "ok", "more": 1})).await,
        StatusCode::UNPROCESSABLE_ENTITY,
        "invalid_body",
    );
    // 500 characters (not bytes) is fine
    ok(call(&x, "PUT", &rest, json!({"text": "é".repeat(500)})).await);
    let mut tq = tenant_question("TQ2");
    tq["customer_reply"] = json!("y".repeat(501));
    refused(
        call(&x, "POST", "/gates", tq).await,
        StatusCode::UNPROCESSABLE_ENTITY,
        "invalid_reply",
    );
}

#[tokio::test]
async fn handover_uses_question_customer_reply_then_default() {
    let x = setup().await;
    let gate = plain_noul(&x).await;
    let mut tq = tenant_question("TQ1");
    tq["customer_reply"] = json!("Own text.");
    ok(call(&x, "POST", "/gates", tq).await);
    ok(call(
        &x,
        "PUT",
        &format!("/gates/{gate}/customer-reply"),
        json!({"text": "Setting text."}),
    )
    .await);
    let qs = design(&x, DesignOf::Draft).await;
    let text = |k: &str, d| library::customer_text(find(&qs, k), d);
    assert_eq!(
        text(&gate, GateDecision::Handover).as_deref(),
        Some("Setting text.")
    );
    assert_eq!(
        text("TQ1", GateDecision::Block).as_deref(),
        Some("Own text.")
    );
    let other = qs
        .iter()
        .find(|q| q.key != gate && q.key != "TQ1")
        .unwrap()
        .key
        .clone();
    assert_eq!(
        text(&other, GateDecision::Handover).as_deref(),
        Some(DEFAULT_HANDOVER_REPLY)
    );
    assert_eq!(
        text(&other, GateDecision::Block).as_deref(),
        Some(DEFAULT_BLOCK_REPLY)
    );
    assert_eq!(text(&other, GateDecision::Allow), None);
}

#[tokio::test]
async fn gate_setting_key_matches_fixture_ledger() {
    let e = common::env().await;
    let t = e.state.design.target("gate_setting").unwrap();
    let fixture: Value =
        serde_json::from_str(include_str!("../fixtures/design-kinds.json")).unwrap();
    let entry = fixture
        .as_array()
        .unwrap()
        .iter()
        .find(|k| k["kind"] == json!("gate_setting"))
        .expect("the fixture has gate_setting");
    assert_eq!(entry["scope"], json!("job"));
    assert_eq!(entry["projection"], json!(false));
    assert!(!t.is_projection());
    for s in entry["samples"].as_array().unwrap() {
        let r = s["ref"].as_object().unwrap().clone();
        assert_eq!(json!(t.key(&r)), s["key"]);
    }
}

#[tokio::test]
async fn gate_setting_full_contract() {
    let e = common::env().await;
    let r = |v: Value| v.as_object().cloned().unwrap();
    design_contract::run_all(
        &e,
        "gate_setting",
        &[
            (
                r(json!({"gate": "GC"})),
                json!({"enabled": false, "customer_reply": null}),
            ),
            (
                r(json!({"gate": "TQ9"})),
                json!({"enabled": null, "customer_reply": "We will call you."}),
            ),
        ],
        Some("as the library has it"),
    )
    .await;
}

// ---- reviewGates: the tenant accepts the template's gate questions as they are -----------------------------------

/// The gates area as the draft readiness reads it now: (status, `gates_unreviewed` gaps).
async fn gates_area(x: &Fx) -> (AreaStatus, usize) {
    let st = &x.e.state;
    let jr = x.f.job_ref();
    let mut tx = x.f.job.begin(&st.db).await.unwrap();
    let checked = readiness::checked(&mut tx, st.compiler.as_ref(), &jr, ReadOf::Draft)
        .await
        .unwrap();
    let cx = checked.cx(&st.design, st.compiler.as_ref());
    let a = GatesReadiness.assess(&mut tx, &cx).await.unwrap();
    tx.commit().await.unwrap();
    assert_eq!(a.area.key, AreaKey::Gates);
    let gaps = a
        .go_live
        .iter()
        .filter(|g| g.cause.as_deref() == Some(GATES_UNREVIEWED))
        .count();
    (a.area.status, gaps)
}

/// A fingerprint of the draft's pinned compile: the effective-config hash plus the compiled gate catalogue (what
/// gate compilation produces; the `_reviewed` marker must change neither).
async fn compiled_bundle_hash(x: &Fx) -> String {
    let mut tx = x.f.job.begin(&x.e.state.db).await.unwrap();
    let d = RuntimeDesign::load(&mut tx, &x.e.state.design, &x.f.job_ref(), &DesignOf::Draft)
        .await
        .unwrap();
    let compiled = templates::compile_pinned(&mut tx, &d.pins, &d.selection, job_key(&d.pins))
        .await
        .unwrap()
        .unwrap_or_else(|e| panic!("the template compiles: {}", e.len()));
    tx.commit().await.unwrap();
    format!(
        "{}|{}",
        compiled.effective.hash,
        serde_json::to_string(&compiled.catalogue.gates).unwrap()
    )
}

async fn review(x: &Fx) -> (StatusCode, Value) {
    call(x, "POST", "/gates/review", json!({})).await
}

#[tokio::test]
async fn review_clears_gates_unreviewed() {
    let x = setup().await;
    let (status, gaps) = gates_area(&x).await;
    assert_eq!(
        (status, gaps),
        (AreaStatus::Warn, 1),
        "a fresh template job"
    );
    let got = review(&x).await;
    assert_eq!(got.0, StatusCode::NO_CONTENT, "{}", got.1);
    let (status, gaps) = gates_area(&x).await;
    assert_eq!((status, gaps), (AreaStatus::Ok, 0));
    // the marker is a setting row at the reserved key, written by the designer
    let (gate, by): (String, String) =
        sqlx::query_as("SELECT gate, updated_by FROM job_gate_question_setting WHERE job_id = $1")
            .bind(x.f.job.job_id)
            .fetch_one(&x.e.owner)
            .await
            .unwrap();
    assert_eq!(gate, "_reviewed");
    assert!(!by.is_empty());
    // idempotent: a second review is still one row, still reviewed
    assert_eq!(review(&x).await.0, StatusCode::NO_CONTENT);
    assert_eq!(settings_rows(&x).await, 1);
    assert_eq!(gates_area(&x).await, (AreaStatus::Ok, 0));
}

#[tokio::test]
async fn review_leaves_the_compiled_bundle_and_questions_unchanged() {
    let x = setup().await;
    let before_hash = compiled_bundle_hash(&x).await;
    let before = questions(&x).await;
    assert_eq!(review(&x).await.0, StatusCode::NO_CONTENT);
    assert_eq!(compiled_bundle_hash(&x).await, before_hash);
    assert_eq!(questions(&x).await, before, "no question changed");
    // the runtime fold ignores the marker too
    let qs = design(&x, DesignOf::Draft).await;
    assert!(qs.iter().all(|q| q.key != "_reviewed"));
}

#[tokio::test]
async fn review_then_a_real_refinement_stays_reviewed() {
    let x = setup().await;
    assert_eq!(review(&x).await.0, StatusCode::NO_CONTENT);
    let gate = plain_noul(&x).await;
    ok(call(
        &x,
        "PUT",
        &format!("/gates/{gate}/enabled"),
        json!({"enabled": false}),
    )
    .await);
    assert_eq!(gates_area(&x).await, (AreaStatus::Ok, 0));
    // turning it back on removes that question's own row; the marker stays
    ok(call(
        &x,
        "PUT",
        &format!("/gates/{gate}/enabled"),
        json!({"enabled": true}),
    )
    .await);
    assert_eq!(settings_rows(&x).await, 1);
    assert_eq!(gates_area(&x).await, (AreaStatus::Ok, 0));
}

async fn draft_change_audits(x: &Fx) -> i64 {
    sqlx::query_scalar(
        "SELECT count(*) FROM audit_event WHERE action = 'job.draft_change' AND job = $1",
    )
    .bind(&x.f.job.job_key)
    .fetch_one(&x.e.owner)
    .await
    .unwrap()
}

#[tokio::test]
async fn review_needs_job_designer_and_is_audited() {
    let x = setup().await;
    let (s, _) = send(
        &x.e.app,
        common::json(
            "POST",
            &format!("/api/jobs/{}/gates/review", x.f.job.job_key),
            Some(&x.observer),
            json!({}),
        ),
    )
    .await;
    assert_eq!(s, StatusCode::FORBIDDEN);
    assert_eq!(
        settings_rows(&x).await,
        0,
        "a refused review writes nothing"
    );
    let before = draft_change_audits(&x).await;
    assert_eq!(review(&x).await.0, StatusCode::NO_CONTENT);
    assert_eq!(
        draft_change_audits(&x).await,
        before + 1,
        "one draft_change audit row"
    );
    let l = ledger(&x).await;
    assert!(
        l.iter()
            .any(|(k, kind, page, _)| k == "gate-setting:_reviewed"
                && kind == "gate_setting"
                && page == "J7"),
        "{l:?}"
    );
}

/// @verify=CALGUARD-2: a `safety: true` gate rule refinement that clears `min_confidence` (or sets it below
/// the measured floor 0.6) is refused with a typed 422 `safety_confidence_floor` and the stored and effective
/// rule stay unchanged; a refinement at or above the floor saves, and non-safety gates keep their current
/// rule validation (`min_confidence: null` still saves).
#[tokio::test]
async fn calguard_2_safety_gate_rule_cannot_drop_below_the_confidence_floor() {
    let x = setup().await;
    let safety = safety_choice(&x).await;
    let rest = format!("/gates/{safety}/rule");

    // A valid safety refinement first: it becomes the rule a refused write must leave untouched.
    let good =
        json!({"fire_when": "gte", "threshold": 0.9, "fire_values": null, "min_confidence": 0.7});
    let b = ok(call(&x, "PUT", &rest, json!({"rule": good})).await);
    assert_eq!(b["safety"], json!(true));
    assert_eq!(b["rule_refined"], json!(true));
    assert_eq!(b["rule"]["min_confidence"], json!(0.7));
    let ledger_before = ledger(&x).await;
    let stored_before = stored_rule(&x, &safety).await;
    assert_eq!(
        stored_before.as_ref().unwrap()["min_confidence"],
        json!(0.7)
    );

    // Null and below-floor refinements are refused with a typed 422 and write nothing.
    for min in [Value::Null, json!(0.59), json!(0.2)] {
        refused(
            call(
                &x,
                "PUT",
                &rest,
                json!({"rule": {
                    "fire_when": "gte",
                    "threshold": 0.9,
                    "fire_values": null,
                    "min_confidence": min
                }}),
            )
            .await,
            StatusCode::UNPROCESSABLE_ENTITY,
            "safety_confidence_floor",
        );
    }
    assert_eq!(
        ledger(&x).await,
        ledger_before,
        "a refused rule writes no draft"
    );
    assert_eq!(stored_rule(&x, &safety).await, stored_before);
    let q = by_key(&questions(&x).await, &safety).clone();
    assert_eq!(q["rule"]["threshold"], json!(0.9));
    assert_eq!(q["rule"]["min_confidence"], json!(0.7));
    assert_eq!(q["rule_refined"], json!(true));

    // At the floor saves; so does anything above it.
    for min in [0.6, 0.85] {
        let b = ok(call(
            &x,
            "PUT",
            &rest,
            json!({"rule": {
                "fire_when": "gte",
                "threshold": 0.9,
                "fire_values": null,
                "min_confidence": min
            }}),
        )
        .await);
        assert_eq!(b["rule"]["min_confidence"], json!(min));
    }

    // A non-safety gate keeps the current validation: null min_confidence still saves.
    let noul = plain_noul(&x).await;
    let b = ok(call(
        &x,
        "PUT",
        &format!("/gates/{noul}/rule"),
        json!({"rule": {
            "fire_when": "gte",
            "threshold": 0.8,
            "fire_values": null,
            "min_confidence": null
        }}),
    )
    .await);
    assert_eq!(b["safety"], json!(false));
    assert_eq!(b["rule_refined"], json!(true));
    assert_eq!(b["rule"]["threshold"], json!(0.8));
    assert_eq!(b["rule"]["min_confidence"], Value::Null);
}

/// The stored rule refinement of `gate` on `x`'s job, if any.
async fn stored_rule(x: &Fx, gate: &str) -> Option<Value> {
    sqlx::query_scalar("SELECT rule FROM job_gate_rule_refinement WHERE job_id = $1 AND gate = $2")
        .bind(x.f.job.job_id)
        .bind(gate)
        .fetch_one(&x.e.owner)
        .await
        .unwrap()
}

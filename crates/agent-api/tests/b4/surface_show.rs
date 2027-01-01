//! Web presence: `surface.show` — the A2UI producer. A job authors a surface template (an overlay row), the
//! assistant calls `surface.show {template, params}`, and the conversation's own customer stream carries one
//! `kind:"surface"` frame that is stored before it is published (so a reconnect replays it and an inbound action
//! is validated against it). Undeclared templates, values the schema refuses, and a conversation that is not a web
//! chat publish nothing.
use std::sync::Arc;
use std::time::Duration;

use agent_api::conversations::{surface, webchat_stream};
use agent_api::runtime::Env;
use agent_api::runtime::design::DesignCache;
use agent_api::runtime::domain::{OpCall, OpState};
use agent_api::runtime::runner::Runner;
use axum::http::StatusCode;
use serde_json::{Value, json};

use crate::b4::design::put_target;
use crate::b4::flow::{self, Fx};
use crate::common::{self, design_contract, insert_user, json as req, person, send};
use crate::redis_env as r;

/// `(surfaceId, envelopes, dataModel)` of a stored surface, read as the owner (RLS bypassed).
async fn stored(fx: &Fx, conversation: &str, surface_id: &str) -> Option<Value> {
    sqlx::query_scalar(
        "SELECT operations FROM conversation_surface \
          WHERE tenant_id = $1 AND job_id = $2 AND conversation_id = $3 AND surface_id = $4",
    )
    .bind(fx.d.f.tenant)
    .bind(fx.d.f.job.job_id)
    .bind(conversation)
    .bind(surface_id)
    .fetch_optional(&fx.d.e.owner)
    .await
    .unwrap()
}

/// The template the fixture job authors: two slots, one bound into a `Text`.
fn template() -> Value {
    json!({
        "key": "licence_estimate",
        "description": "An estimated licence price",
        "slots": {
            "seats": {"type": "integer", "required": true, "min": 1.0, "max": 2000.0},
            "plan": {"type": "enum", "values": ["basic", "pro"]}
        },
        "components": [
            {"id": "root", "component": "Column", "children": ["title", "seats"]},
            {"id": "title", "component": "Text", "text": "Licence estimate"},
            {"id": "seats", "component": "Text", "text": {"@path": "/seats"}}
        ]
    })
}

/// @verify=surface-template-refused-catalog: a component outside the Basic Catalog is refused at authoring
/// @verify=surface-template-refused-graph: a dangling child reference is refused
/// The designer's save over HTTP: a refused template writes no row, and the same template without the fault does.
#[tokio::test]
async fn a_refused_template_save_is_422_and_writes_no_row() {
    let e = common::env().await;
    let f = design_contract::new_job(&e).await;
    let sub = format!("u-surface-{}", f.tenant.simple());
    insert_user(&e.owner, &sub, f.tenant, "job_designer").await;
    let tok = person(&sub, &[]);
    let uri = format!(
        "/api/jobs/{}/surface-templates/licence_estimate",
        f.job.job_key
    );
    let save = async |body: Value| send(&e.app, req("PUT", &uri, Some(&tok), body)).await;
    let rows = async || -> i64 {
        sqlx::query_scalar(
            "SELECT count(*) FROM job_overlay_row WHERE job_id = $1 AND object = 'surface_template'",
        )
        .bind(f.job.job_id)
        .fetch_one(&e.owner)
        .await
        .unwrap()
    };

    let mut chart = template();
    chart["components"][1]["component"] = json!("Chart");
    let mut dangling = template();
    dangling["components"][0]["children"] = json!(["title", "seats", "cta"]);
    for (body, names) in [(chart, "Chart"), (dangling, "cta")] {
        let (s, b) = save(body).await;
        assert_eq!(s, StatusCode::UNPROCESSABLE_ENTITY, "{b}");
        assert_eq!(b["error"]["code"], json!("invalid_surface_template"), "{b}");
        assert!(
            b["error"]["message"]
                .as_str()
                .is_some_and(|m| m.contains(names)),
            "the refusal names {names}: {b}"
        );
        assert_eq!(rows().await, 0, "{names}: nothing is written");
    }

    let (s, b) = save(template()).await;
    assert_eq!(s, StatusCode::CREATED, "{b}");
    assert_eq!(rows().await, 1);
}

/// The fixture, its target selection, the authored template, a web-chat conversation with its customer ref and the
/// customer message a write is confirmed by.
async fn world(test: &str) -> (Fx, String, String) {
    let fx = flow::setup_latest(test, Env::Test).await;
    put_target(&fx.d).await;
    let (t, j) = (fx.d.f.tenant, fx.d.f.job.job_id);
    sqlx::query(
        "INSERT INTO job_overlay_row (tenant_id, job_id, object, key, kind, item, updated_by) \
         VALUES ($1, $2, 'surface_template', 'licence_estimate', 'extension', $3, 'test')",
    )
    .bind(t)
    .bind(j)
    .bind(template())
    .execute(&fx.d.e.owner)
    .await
    .unwrap();
    let case = "CS-1";
    let conv = format!("conv-{case}");
    sqlx::query(
        "INSERT INTO conversation (tenant_id, job_id, conversation_id, env, channel, customer_id) \
         VALUES ($1, $2, $3, 'test', 'web_chat', 'C-1')",
    )
    .bind(t)
    .bind(j)
    .bind(&conv)
    .execute(&fx.d.e.owner)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO channel_conversation_refs \
            (tenant_id, job_id, conversation_id, side, item_id, channel, external_id, route, updated_at) \
         VALUES ($1, $2, $3, 'customer', NULL, 'web_chat', 'wc-1', '{}'::jsonb, now())",
    )
    .bind(t)
    .bind(j)
    .bind(&conv)
    .execute(&fx.d.e.owner)
    .await
    .unwrap();
    let msg: String = sqlx::query_scalar(
        "INSERT INTO conversation_message (tenant_id, job_id, conversation_id, role, text, case_id, at_ms) \
         VALUES ($1, $2, $3, 'customer', 'forty seats', $4, 1) RETURNING message_id::text",
    )
    .bind(t)
    .bind(j)
    .bind(&conv)
    .bind(case)
    .fetch_one(&fx.d.e.owner)
    .await
    .unwrap();
    flow::insert_case_in(&fx, case, &conv, &flow::current_design(&fx).await).await;
    (fx, conv, msg)
}

/// The runner on a state whose Redis is off, so `published_surface` lands in the local hub the test subscribes to
/// (a test runs no Redis→hub bridge).
fn runner(
    fx: &Fx,
) -> (
    Runner,
    tokio::sync::broadcast::Receiver<agent_api::conversations::hub::Frame>,
) {
    let mut st = fx.d.e.state.clone();
    st.db = fx.rt.clone();
    st.redis = None;
    let rx = st.events.subscribe();
    let rn = Runner::new(fx.bus.clone(), st, Arc::new(DesignCache::default()))
        .unwrap()
        .with_consumer("surface-test")
        .with_consume(r::fast());
    (rn, rx)
}

fn call(fx: &Fx, conv: &str, msg: &str, input: Value) -> OpCall {
    serde_json::from_value(json!({
        "call_id": agent_api::runtime::domain::call_id("CS-1", 0, "surface", 1),
        "case_id": "CS-1", "conversation_id": conv, "phase": 0, "step": "surface", "attempt": 1,
        "agent_role": "assistant", "operation": "surface.show", "variant": null,
        "input": input, "idempotency_key": "CS-1:0:surface", "env": fx.scope.env,
        "release_id": null, "draft_rev": null, "confirm_ref": msg, "initiator": "assistant@test",
        "identity_level": 0, "deadline_ms": 0
    }))
    .unwrap()
}

/// @verify=surface-show-persisted: a shown surface survives a reconnect
/// @verify=surface-show-emitted: the model shows a declared template and the visitor's stream carries it
/// @verify=site-surface-frame: a surface arrives as its own frame kind
/// @verify=WSA-SURFACE.1: the assistant shows the contact-card surface
#[tokio::test]
async fn a_shown_surface_is_stored_and_published() {
    let (fx, conv, msg) = world("surface-show-emit").await;
    let (rn, mut rx) = runner(&fx);
    let res = rn
        .handle(&call(
            &fx,
            &conv,
            &msg,
            json!({"template": "licence_estimate", "params": {"seats": 40}}),
        ))
        .await
        .unwrap();
    assert_eq!(res.state, OpState::Ok, "{res:?}");
    assert_eq!(
        res.output
            .as_ref()
            .and_then(|o| o.get("surface_id"))
            .cloned(),
        Some(json!("licence_estimate"))
    );
    // persist before publish: the row holds the base envelope the client renders
    let ops = stored(&fx, &conv, "licence_estimate")
        .await
        .expect("the surface is stored");
    let ops = ops.as_array().unwrap();
    assert_eq!(ops.len(), 1);
    assert_eq!(ops[0]["version"], "1.0");
    assert_eq!(
        ops[0]["createSurface"]["catalogId"],
        agent_api::interaction::a2ui::CATALOG
    );
    assert_eq!(ops[0]["createSurface"]["dataModel"], json!({"seats": 40}));
    // ... and the visitor's stream carries it as its own frame kind
    let frame = tokio::time::timeout(Duration::from_secs(5), rx.recv())
        .await
        .expect("a frame is published")
        .expect("the hub is live");
    assert_eq!(frame.conversation_id.as_deref(), Some(conv.as_str()));
    assert_eq!(frame.data["kind"], "surface");
    assert_eq!(
        frame.data["surface"][0]["createSurface"]["surfaceId"],
        "licence_estimate"
    );
}

/// @verify=surface-show-unknown-template: an undeclared template key is refused, never rendered
#[tokio::test]
async fn an_undeclared_template_is_refused_and_publishes_nothing() {
    let (fx, conv, msg) = world("surface-show-unknown").await;
    let (rn, mut rx) = runner(&fx);
    let res = rn
        .handle(&call(
            &fx,
            &conv,
            &msg,
            json!({"template": "pricing_grid", "params": {}}),
        ))
        .await
        .unwrap();
    assert_eq!(res.outcome_code.as_deref(), Some("unknown_template"));
    assert!(stored(&fx, &conv, "pricing_grid").await.is_none());
    assert!(rx.try_recv().is_err(), "nothing was published");
}

/// @verify=surface-show-invalid-params: a slot value outside its declared type or set is refused
#[tokio::test]
async fn params_outside_the_schema_are_refused() {
    let (fx, conv, msg) = world("surface-show-params").await;
    let (rn, mut rx) = runner(&fx);
    for params in [
        json!({"seats": "many"}),
        json!({"seats": 5000}),
        json!({"seats": 40, "plan": "gold"}),
        json!({"seats": 40, "unknown": 1}),
        json!({}),
    ] {
        let res = rn
            .handle(&call(
                &fx,
                &conv,
                &msg,
                json!({"template": "licence_estimate", "params": params}),
            ))
            .await
            .unwrap();
        assert_eq!(
            res.outcome_code.as_deref(),
            Some("invalid_input"),
            "{params}"
        );
    }
    assert!(stored(&fx, &conv, "licence_estimate").await.is_none());
    assert!(rx.try_recv().is_err(), "nothing was published");
}

/// @verify=surface-show-unsupported-channel: a conversation that is not a web chat is refused
#[tokio::test]
async fn a_conversation_that_is_not_a_web_chat_is_refused() {
    let (fx, conv, msg) = world("surface-show-channel").await;
    // the same conversation, reached over a channel that is not the customer stream
    sqlx::query(
        "UPDATE channel_conversation_refs SET channel = 'telegram' \
          WHERE tenant_id = $1 AND job_id = $2 AND conversation_id = $3 AND side = 'customer'",
    )
    .bind(fx.d.f.tenant)
    .bind(fx.d.f.job.job_id)
    .bind(&conv)
    .execute(&fx.d.e.owner)
    .await
    .unwrap();
    let (rn, mut rx) = runner(&fx);
    let res = rn
        .handle(&call(
            &fx,
            &conv,
            &msg,
            json!({"template": "licence_estimate", "params": {"seats": 40}}),
        ))
        .await
        .unwrap();
    assert_eq!(res.outcome_code.as_deref(), Some("unsupported_channel"));
    assert!(stored(&fx, &conv, "licence_estimate").await.is_none());
    assert!(rx.try_recv().is_err(), "nothing was published");
}

/// @verify=site-surface-frame: a surface arrives as its own frame kind
/// A staff test chat (`conversation.channel = 'staff'`, no customer channel ref) can render a surface too: the frame
/// lands on its own conversation feed as a `message` event with the same `kind:"surface"` shape and a stable id.
#[tokio::test]
async fn a_staff_test_chat_surface_is_published_on_the_test_chat_feed() {
    let (fx, conv, msg) = world("surface-show-staff").await;
    sqlx::query(
        "UPDATE conversation SET channel = 'staff' \
          WHERE tenant_id = $1 AND job_id = $2 AND conversation_id = $3",
    )
    .bind(fx.d.f.tenant)
    .bind(fx.d.f.job.job_id)
    .bind(&conv)
    .execute(&fx.d.e.owner)
    .await
    .unwrap();
    sqlx::query(
        "DELETE FROM channel_conversation_refs \
          WHERE tenant_id = $1 AND job_id = $2 AND conversation_id = $3",
    )
    .bind(fx.d.f.tenant)
    .bind(fx.d.f.job.job_id)
    .bind(&conv)
    .execute(&fx.d.e.owner)
    .await
    .unwrap();
    let (rn, mut rx) = runner(&fx);
    let res = rn
        .handle(&call(
            &fx,
            &conv,
            &msg,
            json!({"template": "licence_estimate", "params": {"seats": 40}}),
        ))
        .await
        .unwrap();
    assert_eq!(res.state, OpState::Ok, "{res:?}");
    assert!(stored(&fx, &conv, "licence_estimate").await.is_some());
    let frame = tokio::time::timeout(Duration::from_secs(5), rx.recv())
        .await
        .expect("a frame is published")
        .expect("the hub is live");
    assert_eq!(frame.event, "message");
    assert_eq!(frame.conversation_id.as_deref(), Some(conv.as_str()));
    assert_eq!(frame.data["id"], "srf_licence_estimate");
    assert_eq!(frame.data["kind"], "surface");
    assert_eq!(frame.data["conversation_id"], json!(conv));
    assert_eq!(
        frame.data["surface"][0]["createSurface"]["surfaceId"],
        "licence_estimate"
    );
}

/// Invalid stored surfaces are dropped on read (never replayed/served), and valid ones still load.
#[tokio::test]
async fn invalid_stored_surfaces_are_skipped_on_read() {
    let (fx, conv, _msg) = world("surface-read-validation").await;
    let (t, j) = (fx.d.f.tenant, fx.d.f.job.job_id);
    let valid = json!([{"createSurface": {
        "surfaceId": "good", "catalogId": agent_api::interaction::a2ui::CATALOG,
        "components": [
            {"id": "root", "component": "Column", "children": ["t"]},
            {"id": "t", "component": "Text", "text": "ok"}
        ],
        "dataModel": {}
    }}]);
    let invalid = json!([{"createSurface": {
        "surfaceId": "bad", "catalogId": agent_api::interaction::a2ui::CATALOG,
        "components": [
            {"id": "root", "component": "Column", "children": ["missing"]}
        ]
    }}]);
    for (id, ops) in [("good", valid), ("bad", invalid)] {
        sqlx::query(
            "INSERT INTO conversation_surface (tenant_id, job_id, conversation_id, surface_id, operations) \
             VALUES ($1, $2, $3, $4, $5)",
        )
        .bind(t)
        .bind(j)
        .bind(&conv)
        .bind(id)
        .bind(ops)
        .execute(&fx.d.e.owner)
        .await
        .unwrap();
    }
    let mut st = fx.d.e.state.clone();
    st.db = fx.rt.clone();
    st.redis = None;
    let listed = surface::load(&st, t, j, &conv).await.unwrap();
    assert_eq!(
        listed
            .iter()
            .map(|s| s.surface_id.as_str())
            .collect::<Vec<_>>(),
        vec!["good"]
    );
    assert!(
        surface::load_one(&st, t, j, &conv, "bad")
            .await
            .unwrap()
            .is_none()
    );
    assert!(
        surface::load_one(&st, t, j, &conv, "good")
            .await
            .unwrap()
            .is_some()
    );
}

/// The accumulator path: create replaces, patches append to the stored base, delete removes, and a patch with no
/// base is dropped without publishing.
#[tokio::test]
async fn surface_apply_accumulates_create_patch_and_delete() {
    let (fx, conv, _msg) = world("surface-apply").await;
    let (t, j) = (fx.d.f.tenant, fx.d.f.job.job_id);
    let mut st = fx.d.e.state.clone();
    st.db = fx.rt.clone();
    st.redis = None;
    let create = json!({"version": "1.0", "createSurface": {
        "surfaceId": "card", "catalogId": agent_api::interaction::a2ui::CATALOG,
        "components": [
            {"id": "root", "component": "Column", "children": ["t"]},
            {"id": "t", "component": "Text", "text": {"@path": "/seats"}}
        ],
        "dataModel": {"seats": 1}
    }});
    let first = surface::apply(&st, t, j, &conv, "card", std::slice::from_ref(&create))
        .await
        .unwrap()
        .expect("a create publishes");
    assert_eq!(first.as_array().unwrap().len(), 1);
    let patch = json!({"updateDataModel": {"surfaceId": "card", "data": {"seats": 40}}});
    let second = surface::apply(&st, t, j, &conv, "card", std::slice::from_ref(&patch))
        .await
        .unwrap()
        .expect("a patch publishes");
    let second_ops = second.as_array().unwrap();
    assert_eq!(second_ops.len(), 2, "the stored base is kept");
    assert_eq!(second_ops[0]["createSurface"]["surfaceId"], "card");
    assert_eq!(second_ops[1]["updateDataModel"]["data"]["seats"], 40);
    assert_eq!(
        stored(&fx, &conv, "card")
            .await
            .unwrap()
            .as_array()
            .unwrap()
            .len(),
        2
    );
    // a patch with no base is dropped
    let orphan = surface::apply(&st, t, j, &conv, "missing", std::slice::from_ref(&patch))
        .await
        .unwrap();
    assert!(orphan.is_none());
    assert!(stored(&fx, &conv, "missing").await.is_none());
    // a repeated create replaces the base
    let replaced = surface::apply(&st, t, j, &conv, "card", std::slice::from_ref(&create))
        .await
        .unwrap()
        .expect("a create publishes");
    assert_eq!(replaced.as_array().unwrap().len(), 1);
    assert_eq!(
        stored(&fx, &conv, "card")
            .await
            .unwrap()
            .as_array()
            .unwrap()
            .len(),
        1
    );
    // delete removes the row
    let delete = json!({"deleteSurface": {"surfaceId": "card"}});
    let removed = surface::apply(&st, t, j, &conv, "card", std::slice::from_ref(&delete))
        .await
        .unwrap()
        .expect("a delete publishes");
    assert_eq!(removed[0]["deleteSurface"]["surfaceId"], "card");
    assert!(stored(&fx, &conv, "card").await.is_none());
    assert!(
        surface::apply(&st, t, j, &conv, "card", std::slice::from_ref(&delete))
            .await
            .unwrap()
            .is_none(),
        "deleting an absent surface is a no-op"
    );
}

/// The conversation's surfaces are capped and expired consistently on store and read.
#[tokio::test]
async fn surface_store_caps_count_and_prunes_expired() {
    let (fx, conv, _msg) = world("surface-caps").await;
    let (t, j) = (fx.d.f.tenant, fx.d.f.job.job_id);
    let mut st = fx.d.e.state.clone();
    st.db = fx.rt.clone();
    st.redis = None;
    let ops = |id: &str| {
        json!([{"createSurface": {
            "surfaceId": id, "catalogId": agent_api::interaction::a2ui::CATALOG,
            "components": [
                {"id": "root", "component": "Column", "children": ["t"]},
                {"id": "t", "component": "Text", "text": "ok"}
            ]
        }}])
    };
    let count = agent_api::conversations::surface::MAX_SURFACES_PER_CONVERSATION;
    for i in 0..(count + 5) {
        let id = format!("s{i:02}");
        sqlx::query(
            "INSERT INTO conversation_surface (tenant_id, job_id, conversation_id, surface_id, operations, updated_at) \
             VALUES ($1, $2, $3, $4, $5, now() - make_interval(secs => $6))",
        )
        .bind(t)
        .bind(j)
        .bind(&conv)
        .bind(&id)
        .bind(ops(&id))
        .bind(i as f64)
        .execute(&fx.d.e.owner)
        .await
        .unwrap();
    }
    sqlx::query(
        "INSERT INTO conversation_surface (tenant_id, job_id, conversation_id, surface_id, operations, updated_at) \
         VALUES ($1, $2, $3, 'expired', $4, now() - interval '31 days')",
    )
    .bind(t)
    .bind(j)
    .bind(&conv)
    .bind(ops("expired"))
    .execute(&fx.d.e.owner)
    .await
    .unwrap();
    let create = json!([{"createSurface": {
        "surfaceId": "fresh", "catalogId": agent_api::interaction::a2ui::CATALOG,
        "components": [
            {"id": "root", "component": "Column", "children": ["t"]},
            {"id": "t", "component": "Text", "text": "ok"}
        ]
    }}]);
    surface::apply(&st, t, j, &conv, "fresh", create.as_array().unwrap())
        .await
        .unwrap()
        .expect("a fresh surface stores");
    let remaining: Vec<String> = sqlx::query_scalar(
        "SELECT surface_id FROM conversation_surface WHERE conversation_id = $1 ORDER BY surface_id",
    )
    .bind(&conv)
    .fetch_all(&fx.d.e.owner)
    .await
    .unwrap();
    assert_eq!(remaining.len(), count);
    assert!(remaining.contains(&"fresh".to_string()));
    assert!(!remaining.contains(&"expired".to_string()));
    assert!(!remaining.contains(&format!("s{count:02}")));
    assert!(remaining.contains(&"s00".to_string()));
    let loaded = surface::load(&st, t, j, &conv).await.unwrap();
    assert_eq!(loaded.len(), count);
}

/// A surface whose store write fails is not published on the live stream.
#[tokio::test]
async fn a_surface_that_cannot_be_stored_is_not_published() {
    let (fx, _conv, _msg) = world("surface-no-publish").await;
    let mut st = fx.d.e.state.clone();
    st.db = fx.rt.clone();
    st.redis = None;
    let mut rx = st.events.subscribe();
    let scope = agent_api::interaction::Scope {
        tenant: fx.d.f.tenant,
        job_id: fx.d.f.job.job_id,
        job_key: fx.d.f.job.job_key.clone(),
    };
    let payload = json!([{"createSurface": {
        "surfaceId": "card", "catalogId": agent_api::interaction::a2ui::CATALOG,
        "components": [
            {"id": "root", "component": "Column", "children": ["t"]},
            {"id": "t", "component": "Text", "text": "ok"}
        ]
    }}]);
    // the conversation does not exist, so the store write fails (FK) and nothing ships
    let result = webchat_stream::published_surface(
        &st,
        &scope,
        "conv-does-not-exist",
        "web_chat",
        "card",
        &payload,
        "",
    )
    .await;
    assert!(result.is_err(), "the store failure is returned");
    assert!(rx.try_recv().is_err(), "nothing was published");
}

/// @verify=surface-show-offered: the assistant is offered the job's templates
/// @verify=WSA-SURFACE.1: the assistant shows the contact-card surface
/// The assistant's tool offer carries the job's templates, so the model can choose one and fill its slots.
#[test]
fn the_tool_offer_names_the_jobs_templates() {
    use agent_api::design::{DesignOf, JobRef};
    use agent_api::job_design::toolset::ROLE_ASSISTANT;
    use agent_api::runtime::assistant::tools::{self, ToolsetIndex};
    use agent_api::runtime::design::RuntimeDesign;

    struct All;
    impl ToolsetIndex for All {
        fn allows(
            &self,
            _d: &RuntimeDesign,
            _role: &str,
            _activity: Option<&str>,
            _op: &str,
        ) -> bool {
            true
        }
    }
    let design = RuntimeDesign::blank(
        JobRef {
            id: uuid::Uuid::nil(),
            key: "care".into(),
        },
        DesignOf::Draft,
    );
    let offered = tools::offered(&design.catalog, &design, &All, ROLE_ASSISTANT, None);
    let tool = offered
        .iter()
        .find(|t| t.op_key == "surface.show")
        .expect("surface.show is offered");
    assert_eq!(tool.inputs, ["template", "params"]);
    assert!(tool.input_types.is_empty(), "no templates, no list");

    let mut design = design;
    design.surfaces = vec![
        agent_api::interaction::surface_template::parse(&template())
            .expect("the template validates"),
    ];
    let offered = tools::offered(&design.catalog, &design, &All, ROLE_ASSISTANT, None);
    let tool = offered
        .iter()
        .find(|t| t.op_key == "surface.show")
        .expect("surface.show is offered");
    let description = &tool.input_types["template"].description;
    assert!(description.contains("licence_estimate"), "{description}");
    assert!(
        description.contains("seats integer required"),
        "{description}"
    );
}

/// The deployed website `contact_card` template: slots name, email and company; a Card wrapping a Column of
/// Texts and a Button whose action is `contact_request` with the three values as its typed context
/// (docs/runbooks/website-assistant.md §2).
fn contact_card_template() -> Value {
    json!({
        "key": "contact_card",
        "description": "Confirm the visitor's contact details",
        "slots": {
            "name": {"type": "string", "required": true},
            "email": {"type": "string", "required": true},
            "company": {"type": "string"}
        },
        "components": [
            {"id": "root", "component": "Card", "child": "col"},
            {"id": "col", "component": "Column",
             "children": ["title", "name", "email", "company", "submit"]},
            {"id": "title", "component": "Text", "text": "Your details"},
            {"id": "name", "component": "Text", "text": {"@path": "/name"}},
            {"id": "email", "component": "Text", "text": {"@path": "/email"}},
            {"id": "company", "component": "Text", "text": {"@path": "/company"}},
            {"id": "submit", "component": "Button", "child": "submit_label",
             "action": {"event": {"name": "contact_request",
                                   "context": {"name": {"@path": "/name"},
                                               "email": {"@path": "/email"},
                                               "company": {"@path": "/company"}}}}},
            {"id": "submit_label", "component": "Text", "text": "Contact"}
        ]
    })
}

/// @verify=WSA-SURFACE.1: the assistant shows the contact-card surface
/// WSA-SURFACE.1: the `contact_card` template on a website_chat (web-chat) conversation: surface.show with
/// the visitor's name, email and company returns ok, stores the contact_card surface with the params as its
/// data model and publishes one kind:"surface" frame carrying the contact card for the visitor's stream.
#[tokio::test]
async fn the_contact_card_surface_is_shown_on_a_website_chat_turn() {
    let (fx, conv, msg) = world("wsa-surface-contact-card").await;
    sqlx::query(
        "INSERT INTO job_overlay_row (tenant_id, job_id, object, key, kind, item, updated_by) \
         VALUES ($1, $2, 'surface_template', 'contact_card', 'extension', $3, 'test')",
    )
    .bind(fx.d.f.tenant)
    .bind(fx.d.f.job.job_id)
    .bind(contact_card_template())
    .execute(&fx.d.e.owner)
    .await
    .unwrap();
    let (rn, mut rx) = runner(&fx);
    let params = json!({"name": "Ada", "email": "ada@example.test", "company": "Example BV"});
    let res = rn
        .handle(&call(
            &fx,
            &conv,
            &msg,
            json!({"template": "contact_card", "params": params.clone()}),
        ))
        .await
        .unwrap();
    assert_eq!(res.state, OpState::Ok, "{res:?}");
    assert_eq!(
        res.output
            .as_ref()
            .and_then(|o| o.get("surface_id"))
            .cloned(),
        Some(json!("contact_card"))
    );
    // the surface is stored before it is published: the contact card with the visitor's values
    let ops = stored(&fx, &conv, "contact_card")
        .await
        .expect("the contact card is stored");
    let ops = ops.as_array().unwrap();
    assert_eq!(ops.len(), 1);
    let create = &ops[0]["createSurface"];
    assert_eq!(create["surfaceId"], "contact_card");
    assert_eq!(create["catalogId"], agent_api::interaction::a2ui::CATALOG);
    assert_eq!(create["dataModel"], params);
    let components = create["components"].as_array().unwrap();
    assert!(
        components.iter().any(|c| c["component"] == "Card"),
        "{components:?}"
    );
    assert!(
        components.iter().any(
            |c| c["component"] == "Button" && c["action"]["event"]["name"] == "contact_request"
        ),
        "the card's button sends contact_request: {components:?}"
    );
    // ... and the visitor's stream carries it as its own kind:"surface" frame
    let frame = tokio::time::timeout(Duration::from_secs(5), rx.recv())
        .await
        .expect("a frame is published")
        .expect("the hub is live");
    assert_eq!(frame.conversation_id.as_deref(), Some(conv.as_str()));
    assert_eq!(frame.data["kind"], "surface");
    assert_eq!(
        frame.data["surface"][0]["createSurface"]["surfaceId"],
        "contact_card"
    );
    assert_eq!(
        frame.data["surface"][0]["createSurface"]["dataModel"]["email"],
        "ada@example.test"
    );
}

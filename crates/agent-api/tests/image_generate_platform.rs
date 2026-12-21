//! Platform registration for the built-in `image.generate` operation: the image object, the operation row, the
//! activity object binding and expectation, and the assistant grant — all through the documented super_admin
//! routes (docs/runbooks/image-generate-platform-registration.md).
use axum::http::StatusCode;
use serde_json::{Value, json};

use crate::b8::support;
use crate::common::{self, get, json as req, send, super_admin};

const OBJECTS: &str = "/api/platform/objects";
const OPS: &str = "/api/platform/operations";
const ROLES: &str = "/api/platform/agent-roles";

async fn sa(e: &common::TestEnv, method: &str, uri: &str, body: Value) -> (StatusCode, Value) {
    send(&e.app, req(method, uri, Some(&super_admin()), body)).await
}

fn code(b: &Value) -> &str {
    b["error"]["code"].as_str().unwrap_or("")
}

fn image_object() -> Value {
    json!({
        "object": "image",
        "layer_key": "base",
        "label": "Image",
        "tier": "base",
        "description": "A rendered image produced by image.generate.",
        "fields": [
            {"field": "prompt", "data_type": "text", "required": true, "description": "What to draw (1 to 4000 characters)."},
            {"field": "seed", "data_type": "int", "description": "A non-negative seed for a reproducible image (optional)."},
            {"field": "attachment", "data_type": "json", "description": "The conversation attachment reference."},
            {"field": "document", "data_type": "string", "description": "The conveyor document id of the rendered PNG."},
            {"field": "message_id", "data_type": "string", "description": "The agent message the attachment is linked to."},
            {"field": "width", "data_type": "int", "description": "Rendered width in pixels."},
            {"field": "height", "data_type": "int", "description": "Rendered height in pixels."},
            {"field": "elapsed_ms", "data_type": "int", "description": "Render time in milliseconds."}
        ]
    })
}

fn image_operation() -> Value {
    json!({
        "object": "image",
        "verb": "generate",
        "layer_key": "base",
        "modality": "do",
        "op_kind": "standard",
        "is_derive": false,
        "guard_rules": [],
        "identity_level": "0",
        "side_effect": "W",
        "confirm_back": true,
        "idempotency": "key",
        "input_fields": ["prompt", "seed"],
        "output_fields": ["attachment", "document", "message_id", "width", "height", "seed", "elapsed_ms"],
        "description": "Text-to-image render through the conveyor Jeveration action, stored as a conversation attachment.",
        "extra_errors": [
            "invalid_input",
            "image_throttled",
            "image_rate_limited",
            "image_unavailable",
            "image_refused",
            "image_unconfigured",
            "conveyor_unconfigured"
        ]
    })
}

fn activity<'a>(grid: &'a Value, key: &str) -> &'a Value {
    grid["activities"]
        .as_array()
        .expect("activities")
        .iter()
        .find(|a| a["key"] == key)
        .unwrap_or_else(|| panic!("activity {key}"))
}

#[tokio::test]
async fn image_generate_platform_rows_make_the_grant_resolvable_and_the_activity_expect_it() {
    let e = common::env().await;
    let _ = support::content(&e).await;
    // A platform assistant role the job may switch on: enabled, max side effect W (image.generate's effect).
    support::add(
        &e,
        "base",
        "agent_role",
        "assistant",
        json!({"label": "Assistant", "used_by": "test", "max_side_effect": "W", "enabled": true,
               "grants": [], "note": ""}),
    )
    .await;

    let grant_uri = format!("{ROLES}/customer_care_agent/assistant/grants");
    // Without a platform operation row the grant route cannot resolve image.generate: the catalogue is
    // layer_head operations only.
    let (s, b) = sa(
        &e,
        "POST",
        &grant_uri,
        json!({"op": "image.generate", "modalities": ["do"]}),
    )
    .await;
    assert_eq!(s, StatusCode::UNPROCESSABLE_ENTITY, "{b}");
    assert_eq!(code(&b), "unknown_operation");

    // The object the operation and its activity binding name.
    let (s, b) = sa(&e, "POST", OBJECTS, image_object()).await;
    assert_eq!(s, StatusCode::CREATED, "{b}");
    assert_eq!(b["object"], "image");
    assert_eq!(b["layer_key"], "base");

    // The operation row at base: metadata consistent with runtime/catalog.rs builtin_defs.
    let (s, b) = sa(&e, "POST", OPS, image_operation()).await;
    assert_eq!(s, StatusCode::CREATED, "{b}");
    assert_eq!(b["key"], "image.generate");
    assert_eq!(b["side_effect"], "W");
    assert_eq!(b["modality"], "do");
    assert_eq!(b["identity_level"], "0");
    assert_eq!(b["layer_key"], "base");
    assert!(
        b["input_fields"]
            .as_array()
            .unwrap()
            .contains(&json!("prompt"))
    );

    // Bind the object and set the activity's operation expectation through the journey designer routes.
    let activity_key = "support:return";
    let (s, b) = sa(
        &e,
        "PUT",
        &format!(
            "/api/platform/journeys/retail/activities/{activity_key}/objects/image?department=customer_service"
        ),
        json!({"role": "context", "fields": ["prompt", "seed"], "required_inputs": ["prompt"]}),
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{b}");
    let (s, grid) = sa(
        &e,
        "PUT",
        &format!(
            "/api/platform/journeys/retail/activities/{activity_key}/operations/image.generate?department=customer_service"
        ),
        json!({"expectation": "O"}),
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{grid}");
    let a = activity(&grid, activity_key);
    assert!(
        a["objects"]
            .as_array()
            .unwrap()
            .iter()
            .any(|o| o["object"] == "image")
    );
    let op = a["operations"]
        .as_array()
        .unwrap()
        .iter()
        .find(|o| o["op"] == "image.generate")
        .expect("image.generate is expected by the activity");
    assert_eq!(op["required"], json!(false));

    // §2.4b: the department operation_expectation summary row. The script finds the department through
    // GET /api/layers, then writes the row through POST /api/layers/{id}/rows.
    let (s, layers) = send(&e.app, get("/api/layers", Some(&super_admin()))).await;
    assert_eq!(s, StatusCode::OK, "{layers}");
    let dept_id = layers["items"]
        .as_array()
        .unwrap()
        .iter()
        .find(|l| l["key"] == "industry_dept/retail/customer_service")
        .expect("the retail department layer")["id"]
        .as_str()
        .expect("layer id")
        .to_owned();
    let row_uri = format!("/api/layers/{dept_id}/rows");
    let expect_row = json!({
        "kind": "operation_expectation",
        "key": "image.generate",
        "op": "add",
        "fields": {"label": "image.generate", "summary": "optional"}
    });
    let (s, b) = sa(&e, "POST", &row_uri, expect_row.clone()).await;
    assert_eq!(s, StatusCode::CREATED, "{b}");
    // The row route is not idempotent on add: a repeat is 409 duplicate_add (the script treats it as present).
    let (s, b) = sa(&e, "POST", &row_uri, expect_row).await;
    assert_eq!(s, StatusCode::CONFLICT, "{b}");
    assert_eq!(code(&b), "duplicate_add");
    let stored: Option<(String, Value)> = sqlx::query_as(
        "SELECT r.op, r.fields FROM layer_row r JOIN layer l ON l.id = r.layer_id \
          WHERE l.key = 'industry_dept/retail/customer_service' \
            AND r.kind = 'operation_expectation' AND r.key = 'image.generate' AND r.is_current",
    )
    .fetch_optional(&e.owner)
    .await
    .unwrap();
    let (row_op, fields) = stored.expect("stored operation_expectation row");
    assert_eq!(row_op, "add");
    assert_eq!(fields["summary"], "optional");

    // The grant route now resolves image.generate and adds the grant to the assistant role.
    let (s, b) = sa(
        &e,
        "POST",
        &grant_uri,
        json!({"op": "image.generate", "modalities": ["do"]}),
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{b}");
    let grant = b["grants"]
        .as_array()
        .unwrap()
        .iter()
        .find(|g| g["object"] == "image" && g["verb"] == "generate")
        .expect("image.generate grant");
    assert_eq!(grant["modalities"], json!(["do"]));

    // And the platform role editor reads the grant back.
    let (s, b) = send(
        &e.app,
        get(
            &format!("{ROLES}?job=customer_care_agent"),
            Some(&super_admin()),
        ),
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{b}");
    let role = b["items"]
        .as_array()
        .unwrap()
        .iter()
        .find(|r| r["role"] == "assistant")
        .expect("assistant role");
    assert!(
        role["grants"]
            .as_array()
            .unwrap()
            .iter()
            .any(|g| g["object"] == "image" && g["verb"] == "generate")
    );
}

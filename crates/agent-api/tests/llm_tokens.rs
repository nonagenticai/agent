//! Issue #276: per-tenant inference-router tokens for the LLM service rows (`llm_small`, `llm_medium`,
//! `gate_judge`). The estate inference-router lane resolves the tenant's OWN minted inference-router bundle token
//! (crate::tenants::app_licence, the licences bundle-token route for a dependency licence) instead of the shared
//! platform token a row used to store; a third-party BYO `inference_router` endpoint keeps its stored token; a
//! tenant without an inference-router licence fails closed (503 `app_licence_unavailable`); and a 401 on a minted
//! token on the qualify path re-mints once and retries once (the existing `Renewal`).
//! Real Postgres 18 plus in-process fakes: an independent bundle minter per test (common::minter) and a loopback
//! fake router.
use crate::common;

use std::collections::HashMap;
use std::net::{IpAddr, Ipv4Addr};
use std::sync::{Arc, Mutex};

use agent_api::design::DesignOf;
use agent_api::providers::llm::{self, Use};
use agent_api::runtime::design::RuntimeDesign;
use agent_api::runtime::prompt;
use agent_api::tenancy::begin_scoped;
use agent_api::tenants::app_licence::App;
use agent_api::turn::qualify;
use axum::Json;
use axum::Router;
use axum::extract::State;
use axum::http::{HeaderMap, StatusCode};
use axum::routing::post;
use common::design_contract::{self, ContractJob};
use common::minter::{self, MinterFake};
use common::{TestEnv, insert_tenant};
use serde_json::{Value, json};
use uuid::Uuid;

const STORED: &str = "sk-shared-platform-token";
const MINTED: &str = "minted-tenant-router-token";
const MINTED2: &str = "minted-tenant-router-token-2";
const ESTATE: &str = "https://api.nonagentic.ai/inference-router";

/// An env whose bundle minter is `bm` (an independent fake), with the provider secret keys set.
async fn env_with_minter(bm: &MinterFake) -> TestEnv {
    // a reserved `.test` host pinned for this process (as tests/b5/r1_judge.rs does): no real in-cluster name
    let host = format!("router-{}.test", Uuid::new_v4().simple());
    llm::allow_test_internal_host(&host, IpAddr::V4(Ipv4Addr::LOCALHOST));
    let internal = format!("http://{host}:8150/api");
    common::env_with(move |v: &mut HashMap<String, String>| {
        common::services::with_keys(v);
        minter::env(bm, v);
        // the estate inference-router lane is rewritten to the operator's in-cluster endpoint when configured
        v.insert(
            "INTERNAL_INFERENCE_ROUTER_URL".to_string(),
            internal.clone(),
        );
    })
    .await
}

/// @verify=PTT-1: an estate `inference_router` row resolves to the tenant's minted inference-router token (never the
/// stored row token, and it resolves with no stored token at all); the mint is for `app=inference-router`.
#[tokio::test]
async fn an_estate_router_row_resolves_to_the_minted_tenant_token() {
    let bm = minter::start();
    let tenant = Uuid::now_v7();
    bm.grant(tenant, "inference-router", MINTED);
    let e = env_with_minter(&bm).await;
    insert_tenant(&e.owner, tenant, &format!("LlmTokens {tenant}")).await;
    let id = common::services::put(
        &e,
        tenant,
        "llm_small",
        Some("inference-router"),
        "inference_router",
        ESTATE,
        "local-llm",
        STORED,
    )
    .await;
    let mut tx = begin_scoped(&e.state.db, tenant).await.unwrap();
    let r = llm::resolve_service(&mut tx, &e.state, tenant, "llm_small")
        .await
        .expect("resolves")
        .expect("a row serves llm_small");
    tx.commit().await.unwrap();
    assert_eq!(r.provider_id, Some(id));
    assert_eq!(
        r.key.as_ref().map(|k| k.expose()),
        Some(MINTED),
        "the minted per-tenant token, not the stored row token"
    );
    assert_eq!(r.tenant_licence, Some(App::InferenceRouter));
    assert!(
        r.internal_endpoint,
        "the estate lane calls the internal router"
    );
    assert_eq!(r.effective_tenant, Some(tenant));
    let mints = bm.lock().mints.clone();
    assert!(
        mints
            .iter()
            .any(|(t, app, bundle, _)| t == &tenant.to_string()
                && app == "inference-router"
                && bundle == "agent"),
        "{mints:?}"
    );

    // A token-less row (the shared token cleared) still resolves: the token comes from the minter.
    sqlx::query(
        "UPDATE tenant_service_endpoint SET token_sealed = NULL, token_fpr = NULL, token_aad = NULL \
          WHERE tenant_id = $1 AND service = 'llm_small'",
    )
    .bind(tenant)
    .execute(&e.owner)
    .await
    .unwrap();
    let mut tx = begin_scoped(&e.state.db, tenant).await.unwrap();
    let r = llm::resolve_service(&mut tx, &e.state, tenant, "llm_small")
        .await
        .expect("a token-less estate row resolves through the minter")
        .expect("a row serves llm_small");
    tx.commit().await.unwrap();
    assert_eq!(r.key.as_ref().map(|k| k.expose()), Some(MINTED));
    assert_eq!(r.tenant_licence, Some(App::InferenceRouter));
}

/// @verify=PTT-2: a third-party BYO `inference_router` destination keeps its stored token and never mints.
#[tokio::test]
async fn a_byo_router_destination_keeps_its_stored_token() {
    let bm = minter::start();
    let tenant = Uuid::now_v7();
    bm.grant(tenant, "inference-router", MINTED);
    let e = env_with_minter(&bm).await;
    insert_tenant(&e.owner, tenant, &format!("LlmTokens {tenant}")).await;
    common::services::put(
        &e,
        tenant,
        "llm_small",
        Some("acme"),
        "inference_router",
        "https://inference-router.acme.example/api",
        "local-llm",
        STORED,
    )
    .await;
    let mut tx = begin_scoped(&e.state.db, tenant).await.unwrap();
    let r = llm::resolve_service(&mut tx, &e.state, tenant, "llm_small")
        .await
        .expect("resolves")
        .expect("a row serves llm_small");
    tx.commit().await.unwrap();
    assert_eq!(r.base_url, "https://inference-router.acme.example/api");
    assert_eq!(r.key.as_ref().map(|k| k.expose()), Some(STORED));
    assert_eq!(r.tenant_licence, None);
    assert!(
        bm.mint_count() == 0,
        "nothing is minted for a BYO destination: {:?}",
        bm.lock().mints
    );
}

/// @verify=PTT-4: the minter is configured and licences refuses (the tenant holds no inference-router licence):
/// resolve fails closed with 503 `app_licence_unavailable` and never falls back to the stored shared token.
#[tokio::test]
async fn a_tenant_without_an_inference_router_licence_fails_closed() {
    let bm = minter::start();
    let tenant = Uuid::now_v7();
    let e = env_with_minter(&bm).await;
    insert_tenant(&e.owner, tenant, &format!("LlmTokens {tenant}")).await;
    common::services::put(
        &e,
        tenant,
        "gate_judge",
        Some("inference-router"),
        "inference_router",
        ESTATE,
        "local-llm",
        STORED,
    )
    .await;
    let mut tx = begin_scoped(&e.state.db, tenant).await.unwrap();
    let err = llm::resolve_service(&mut tx, &e.state, tenant, "gate_judge")
        .await
        .expect_err("no licence: fail closed");
    tx.commit().await.unwrap();
    assert_eq!(err.code(), "app_licence_unavailable", "{err:?}");
    assert_eq!(bm.mint_count(), 1, "the refusal came from the minter");
}

/// A fake router on a loopback port; `accept` is the one bearer it answers 200 to, others get 401.
type Seen = Arc<Mutex<Vec<String>>>;

async fn completions(
    State((seen, accept)): State<(Seen, Arc<Mutex<String>>)>,
    h: HeaderMap,
) -> (StatusCode, Json<Value>) {
    let bearer = h
        .get("authorization")
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.strip_prefix("Bearer "))
        .unwrap_or("")
        .to_string();
    seen.lock().unwrap().push(bearer.clone());
    if bearer == *accept.lock().unwrap() {
        (
            StatusCode::OK,
            Json(json!({
                "choices": [{"message": {"content": "{\"context_space\": null, \"slots\": {}}"}, "finish_reason": "stop"}],
                "usage": {"prompt_tokens": 1, "completion_tokens": 1},
            })),
        )
    } else {
        (StatusCode::UNAUTHORIZED, Json(json!({"error": "no"})))
    }
}

/// @verify=PTT-3: a 401 on the minted tenant token on the qualify path drops the cached token, mints once and
/// resends once; the second bearer is the fresh mint.
#[tokio::test]
async fn a_401_on_a_minted_token_remints_and_retries_once() {
    let seen: Seen = Arc::new(Mutex::new(Vec::new()));
    let accept = Arc::new(Mutex::new(MINTED2.to_string()));
    let app = Router::new()
        .route("/api/chat/completions", post(completions))
        .with_state((seen.clone(), accept.clone()));
    let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = l.local_addr().unwrap().port();
    tokio::spawn(async move { axum::serve(l, app).await.unwrap() });
    let internal_host = format!("router-{}.test", Uuid::new_v4().simple());
    llm::allow_test_internal_host(&internal_host, IpAddr::V4(Ipv4Addr::LOCALHOST));
    let internal_router = format!("http://{internal_host}:{port}/api");
    let internal_for_env = internal_router.clone();
    let bm = minter::start();
    let tenant = Uuid::now_v7();
    bm.grant(tenant, "inference-router", MINTED);
    let bm_env = bm.clone();
    let e = common::env_with(move |v: &mut HashMap<String, String>| {
        common::services::with_keys(v);
        minter::env(&bm_env, v);
        v.insert(
            "INTERNAL_INFERENCE_ROUTER_URL".to_string(),
            internal_for_env.clone(),
        );
    })
    .await;
    let f: ContractJob = design_contract::new_job_for(&e, tenant).await;
    common::services::put(
        &e,
        tenant,
        "llm_small",
        Some("inference-router"),
        "inference_router",
        ESTATE,
        "local-llm",
        STORED,
    )
    .await;
    let st = &e.state;
    let mut tx = begin_scoped(&st.db, tenant).await.unwrap();
    let r = llm::resolve(
        &mut tx,
        st,
        tenant,
        &f.job_ref(),
        Use::Qualify,
        &DesignOf::Live,
    )
    .await
    .expect("resolves")
    .expect("a row serves qualify");
    tx.commit().await.unwrap();
    assert_eq!(r.key.as_ref().map(|k| k.expose()), Some(MINTED));
    // licences rotates the tenant's token: the cached mint (MINTED) is now refused, a fresh mint answers MINTED2.
    bm.grant(tenant, "inference-router", MINTED2);
    let m = qualify::model(st, tenant, r)
        .await
        .unwrap()
        .expect("openai-compatible with a key");
    let design = RuntimeDesign::blank(f.job_ref(), DesignOf::Live);
    let p = prompt::assemble(&(&design).into(), None, None);
    let (out, _) = qualify::extract(
        &m,
        "where is my order?",
        None,
        &design.spaces,
        &design.settings,
        &p,
        None,
    )
    .await;
    assert!(out.is_ok(), "{out:?}");
    assert_eq!(
        *seen.lock().unwrap(),
        vec![MINTED.to_string(), MINTED2.to_string()],
        "first call with the cached mint, then one retry with the fresh mint"
    );
    assert!(
        bm.lock()
            .mints
            .iter()
            .filter(|(_, app, _, _)| app == "inference-router")
            .count()
            >= 2,
        "the second token was minted after the 401"
    );
}

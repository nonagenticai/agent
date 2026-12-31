//! [`extract`] names the billed tenant (`X-Effective-Tenant-Id`) to the platform model only (agent#71): the
//! inference-router bills the internal call to it, and a tenant's own provider never learns our tenant id.

use std::sync::{Arc, Mutex};

use crate::providers::llm::Kind;
use axum::http::HeaderMap;

use super::*;

/// A fake chat-completions upstream recording each request's `X-Effective-Tenant-Id` (`None` when absent).
async fn upstream() -> (String, Arc<Mutex<Vec<Option<String>>>>) {
    let seen = Arc::new(Mutex::new(Vec::new()));
    let s2 = seen.clone();
    let app = axum::Router::new().route(
        "/v1/chat/completions",
        axum::routing::post(move |h: HeaderMap| {
            let seen = s2.clone();
            async move {
                seen.lock().unwrap().push(
                    h.get("x-effective-tenant-id")
                        .and_then(|v| v.to_str().ok())
                        .map(String::from),
                );
                axum::Json(json!({
                    "choices": [{"message": {"content": "{\"context_space\": null, \"slots\": {}}"}}],
                    "usage": {"prompt_tokens": 1, "completion_tokens": 1}
                }))
            }
        }),
    );
    let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = l.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(l, app).await.unwrap() });
    (format!("http://{addr}/v1"), seen)
}

/// A [`Model`] as [`model`] builds it: the internal arm carries `ResolvedLlm.effective_tenant`, a tenant provider's
/// arm `None`.
fn model_at(url: &str, provider_id: &str, funding: &str, effective_tenant: Option<Uuid>) -> Model {
    Model {
        http: reqwest::Client::new(),
        url: url.into(),
        token: "tok".into(),
        model: "m".into(),
        provider_id: provider_id.into(),
        funding: funding.into(),
        api_format: "openai_chat".into(),
        effective_tenant,
        actor: None,
        renew: None,
    }
}

async fn call(m: &Model) -> LlmUsage {
    let (out, usage) = extract(
        m,
        "hi",
        None,
        &SpaceCatalog::new(vec![]),
        &BTreeMap::new(),
        &SystemMessage::default(),
        None,
    )
    .await;
    assert!(out.is_ok(), "the fake answers every call");
    usage
}

// Guards qualify.rs `extract`: `if let Some(t) = m.effective_tenant { call = call.header(EFFECTIVE_TENANT_HEADER,
// t.to_string()) }`. Delete it and the platform call carries no tenant (first element `None`); send it
// unconditionally (or the wrong value) and the tenant-provider call or the equality fails.
#[tokio::test]
async fn extract_names_the_tenant_to_the_platform_model_and_never_to_a_tenant_provider() {
    let (url, seen) = upstream().await;
    let tenant = Uuid::new_v4();
    assert_ne!(tenant, Uuid::nil());

    let platform = Uuid::new_v4().to_string();
    let internal = model_at(&url, &platform, "local_gpu", Some(tenant));
    let usage = call(&internal).await;
    assert_eq!(usage.provider_id, platform);

    let byo = model_at(&url, &Uuid::new_v4().to_string(), "tenant_byo", None);
    let usage = call(&byo).await;
    assert_eq!(usage.funding, "tenant_byo");

    let seen = seen.lock().unwrap().clone();
    assert_eq!(seen, vec![Some(tenant.to_string()), None]);
    assert!(
        !seen.contains(&Some(Uuid::nil().to_string())),
        "never the nil tenant: {seen:?}"
    );
}

/// A fake chat-completions upstream recording each request's X-App-Id, X-Project-Id and X-Actor-Id.
async fn identity_upstream() -> (String, Arc<Mutex<Vec<[Option<String>; 3]>>>) {
    let seen: Arc<Mutex<Vec<[Option<String>; 3]>>> = Arc::default();
    let s2 = seen.clone();
    let app = axum::Router::new().route(
        "/v1/chat/completions",
        axum::routing::post(move |h: HeaderMap| {
            let seen = s2.clone();
            async move {
                let get = |k: &str| h.get(k).and_then(|v| v.to_str().ok()).map(String::from);
                seen.lock()
                    .unwrap()
                    .push([get("x-app-id"), get("x-project-id"), get("x-actor-id")]);
                axum::Json(json!({
                    "choices": [{"message": {"content": "{\"context_space\": null, \"slots\": {}}"}}],
                    "usage": {"prompt_tokens": 1, "completion_tokens": 1}
                }))
            }
        }),
    );
    let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = l.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(l, app).await.unwrap() });
    (format!("http://{addr}/v1"), seen)
}

// Guards `model_in` on a keyed BYO service endpoint: the endpoint's model, token and format reach the
// call, and no platform/router identity header is added (BYO only).
#[tokio::test]
async fn model_builds_a_keyed_byo_service_model_without_router_identity() {
    let (url, seen) = identity_upstream().await;
    let port = reqwest::Url::parse(&url).unwrap().port().unwrap();
    crate::services::policy::allow_test_loopback_port(port);
    let tenant = Uuid::new_v4();
    let provider = Uuid::new_v4();
    let resolved = ResolvedLlm {
        provider_id: Some(provider),
        base_url: url,
        model: "m".into(),
        kind: Kind::Openai,
        funding: "tenant_byo",
        key: Some(crate::providers::llm::LlmKey::for_test("sk-byo-test")),
        voice: None,
        language: None,
        effective_tenant: None,
        actor: None,
        tenant_licence: None,
        api_format: "openai_chat".into(),
        service: "llm_small".into(),
        internal_endpoint: false,
    };
    let m = model_in(&netguard::Policy::default(), tenant, resolved)
        .await
        .unwrap()
        .expect("a keyed OpenAI-compatible service builds a model");
    let usage = call(&m).await;
    assert_eq!(usage.provider_id, provider.to_string());
    assert_eq!(usage.model, "m");
    assert_eq!(usage.funding, "tenant_byo");
    assert_eq!(*seen.lock().unwrap(), [[None, None, None]]);
}

// Guards the inference-router project attribution: a tenant-billed call carries the whole router identity
// (X-App-Id, X-Project-Id, X-Actor-Id) beside X-Effective-Tenant-Id, not only the tenant header.
#[tokio::test]
async fn extract_carries_the_router_identity_when_billed_to_a_tenant() {
    let (url, seen) = identity_upstream().await;
    let tenant = Uuid::new_v4();
    let actor = Uuid::new_v4();
    let m = Model {
        http: reqwest::Client::new(),
        url,
        token: "tok".into(),
        model: "m".into(),
        provider_id: "llm_small".into(),
        funding: "tenant_byo".into(),
        api_format: "openai_chat".into(),
        effective_tenant: Some(tenant),
        actor: Some(actor),
        renew: None,
    };
    let _ = call(&m).await;
    assert_eq!(
        *seen.lock().unwrap(),
        [[
            Some("agent".to_string()),
            Some(crate::providers::llm::tenant_level_project_id(tenant).to_string()),
            Some(actor.to_string()),
        ]]
    );
}

//! Per-tenant platform-app licences, MINTED ON DEMAND (migration 0216, crate::tenants::app_licence): the bundle
//! minter caches a token until `expires_at` minus 30 s, drops its Keycloak client token on a 401 and retries once,
//! rejects an echo for another tenant / app / bundle, and fails closed unconfigured; provisioning ensures the bundle,
//! mints, smokes as the tenant and records STATUS only (no token column); nothing is ever revoked.
//! Real Postgres 18 plus in-process fakes: licences admin (fakes::upstream: ensure), the Keycloak token + bundle-token
//! minter (common::minter) and the strata smoke targets (here), which accept exactly one token. Inference-router is
//! never provisioned: signups are BYO only (owner ruling 2026-12-30).
use crate::common;

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use agent_api::audit::Actor;
use agent_api::tenancy::begin_scoped;
use agent_api::tenants::app_licence::{
    ALL, App, AppToken, MintError, Provisioned, invalidate, provision_app, provision_tenant, token,
};
use axum::Router;
use axum::extract::State;
use axum::http::{HeaderMap, StatusCode};
use axum::routing::get;
use common::fakes::{self, Upstream, lock};
use common::minter::{self, MinterFake};
use common::{TestEnv, insert_tenant};
use uuid::Uuid;

const GOOD: &str = "tenant-token-good";
const SIGNUP_ENABLED: &str = "EARLY_ACCESS_SIGNUP_ENABLED";

#[derive(Default)]
struct Smoke {
    /// Refuse even the good token (the smoke must fail).
    refuse_good: bool,
    /// Accept ANY token (an upstream that does not enforce licences).
    accept_all: bool,
    /// `(path, bearer)` of every request, in order.
    seen: Vec<(String, String)>,
}

type SmokeState = Arc<Mutex<Smoke>>;

async fn answer(s: &SmokeState, path: &str, h: &HeaderMap) -> StatusCode {
    let bearer = h
        .get("authorization")
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.strip_prefix("Bearer "))
        .unwrap_or("")
        .to_string();
    let mut g = s.lock().unwrap();
    g.seen.push((path.to_string(), bearer.clone()));
    if g.accept_all || (bearer == GOOD && !g.refuse_good) {
        StatusCode::OK
    } else {
        StatusCode::UNAUTHORIZED
    }
}

async fn stores(State(s): State<SmokeState>, h: HeaderMap) -> StatusCode {
    answer(&s, "/api/stores", &h).await
}
async fn jobs(State(s): State<SmokeState>, h: HeaderMap) -> StatusCode {
    answer(&s, "/api/ingest/jobs", &h).await
}

async fn smoke_target() -> (String, SmokeState) {
    let state: SmokeState = Arc::default();
    let app = Router::new()
        .route("/api/stores", get(stores))
        .route("/api/ingest/jobs", get(jobs))
        .with_state(state.clone());
    let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", l.local_addr().unwrap());
    // The deployment strata URL goes through the destination policy (DEST-1): admit the local fake.
    common::services::allow_loopback_url(&url);
    tokio::spawn(async move { axum::serve(l, app).await.unwrap() });
    (url, state)
}

struct Fx {
    e: TestEnv,
    up: Upstream,
    minter: MinterFake,
    smoke: SmokeState,
    tenant: Uuid,
}

async fn fx(configure_strata: bool) -> Fx {
    fx_with(configure_strata, true).await
}

/// `minter_configured` false = no `BUNDLE_MINTER_*` in the process.
async fn fx_with(configure_strata: bool, minter_configured: bool) -> Fx {
    fx_extra(configure_strata, minter_configured, &[]).await
}

async fn fx_extra(configure_strata: bool, minter_configured: bool, extra: &[(&str, &str)]) -> Fx {
    let up = fakes::upstream().await;
    let (url, smoke) = smoke_target().await;
    let tenant = Uuid::now_v7();
    let bm = minter::start();
    for app in ALL {
        bm.grant(tenant, app.key(), GOOD);
    }
    let e = common::env_with(|v: &mut HashMap<String, String>| {
        fakes::identity_env(&up, v);
        if extra.iter().any(|(k, _)| *k == SIGNUP_ENABLED) {
            fakes::signup_env(&up, v);
        }
        if minter_configured {
            minter::env(&bm, v);
        } else {
            v.retain(|k, _| !k.starts_with("BUNDLE_MINTER_"));
        }
        if configure_strata {
            for (u, t) in [
                ("STRATA_RAG_URL", "STRATA_RAG_TOKENS"),
                ("STRATA_INGEST_URL", "STRATA_INGEST_TOKENS"),
            ] {
                v.insert(u.into(), url.clone());
                v.insert(t.into(), format!("{}:static-{u}", Uuid::now_v7()));
            }
        }
        for (k, val) in extra {
            v.insert((*k).to_string(), (*val).to_string());
        }
    })
    .await;
    insert_tenant(&e.owner, tenant, "Globex").await;
    Fx {
        e,
        up,
        minter: bm,
        smoke,
        tenant,
    }
}

fn actor() -> Actor {
    Actor::system("service:app-licences-test")
}

async fn read(f: &Fx, app: App) -> Option<AppToken> {
    let mut tx = begin_scoped(&f.e.state.db, f.tenant).await.unwrap();
    let t = token(&f.e.state, &mut tx, f.tenant, app).await.unwrap();
    tx.commit().await.unwrap();
    t
}

async fn status_rows(
    f: &Fx,
) -> Vec<(String, Option<String>, Option<String>, bool, Option<String>)> {
    sqlx::query_as(
        "SELECT app_key, licence_id, token_id, provisioned_at IS NOT NULL, last_error \
           FROM tenant_app_licence WHERE tenant_id = $1 ORDER BY app_key",
    )
    .bind(f.tenant)
    .fetch_all(&f.e.owner)
    .await
    .unwrap()
}

#[tokio::test]
async fn token_is_none_without_a_licence() {
    let f = fx(true).await;
    let other = Uuid::now_v7();
    insert_tenant(&f.e.owner, other, "Initech").await;
    let mut tx = begin_scoped(&f.e.state.db, other).await.unwrap();
    for app in ALL {
        // licences answers 404 no_app_licence: fail closed, not an error
        let t = token(&f.e.state, &mut tx, other, app).await.unwrap();
        assert!(t.is_none(), "{}", app.key());
    }
}

#[tokio::test]
async fn app_token_debug_is_redacted() {
    let t = AppToken::new("never-print-me");
    assert_eq!(format!("{t:?}"), "AppToken(<redacted>)");
    assert!(!format!("{t:#?}").contains("never-print-me"));
}

#[tokio::test]
async fn an_unconfigured_minter_gives_no_token_and_a_visible_retry() {
    let f = fx_with(true, false).await;
    assert!(!f.e.state.bundle_minter.configured());
    assert!(read(&f, App::InferenceRouter).await.is_none());
    let err = provision_app(&f.e.state, f.tenant, App::StrataRag, &actor())
        .await
        .unwrap()
        .expect_err("no minter");
    assert_eq!(
        (err.code, err.retry),
        ("bundle_minter_not_configured", true)
    );
    assert_eq!(f.minter.mint_count(), 0);
}

#[tokio::test]
async fn a_mint_is_cached_until_expiry_minus_the_skew() {
    let f = fx(true).await;
    let m = &f.e.state.bundle_minter;
    let first = m.mint(f.tenant, App::StrataRag).await.unwrap();
    let second = m.mint(f.tenant, App::StrataRag).await.unwrap();
    assert_eq!(first.token.expose(), GOOD);
    assert_eq!(second.licence_id, "lic-strata-rag");
    assert_eq!(
        f.minter.mint_count(),
        1,
        "the second call is served from the cache"
    );
    assert_eq!(f.minter.lock().client_token_calls, 1);
    {
        let g = f.minter.lock();
        let (tenant, app, bundle, ttl) = g.mints[0].clone();
        assert_eq!(
            (tenant, app, bundle, ttl),
            (
                f.tenant.to_string(),
                "strata-rag".into(),
                "agent".into(),
                "15".into()
            )
        );
    }
    // another app of the tenant is its own entry
    m.mint(f.tenant, App::StrataIngest).await.unwrap();
    assert_eq!(f.minter.mint_count(), 2);
    assert_eq!(
        f.minter.lock().client_token_calls,
        1,
        "the client token is cached too"
    );
    // an upstream 401 drops the entry: the next call mints anew
    invalidate(&f.e.state, f.tenant, App::StrataRag);
    m.mint(f.tenant, App::StrataRag).await.unwrap();
    assert_eq!(f.minter.mint_count(), 3);
}

#[tokio::test]
async fn concurrent_cold_cache_callers_mint_one_token() {
    let f = fx(true).await;
    let m = f.e.state.bundle_minter.clone();
    f.minter.lock().mint_delay_ms = 150;
    let tenant = f.tenant;
    let calls = (0..8).map(|_| {
        let m = m.clone();
        async move { m.mint(tenant, App::StrataRag).await.expect("mint") }
    });
    let results = futures_util::future::join_all(calls).await;
    assert_eq!(
        f.minter.mint_count(),
        1,
        "one mint for concurrent cold-cache callers of the same key"
    );
    assert_eq!(
        f.minter.lock().client_token_calls,
        1,
        "the client token is fetched once too"
    );
    for r in &results {
        assert_eq!(r.token.expose(), GOOD);
        assert_eq!(r.licence_id, "lic-strata-rag");
    }
    // a later call still hits the cache
    m.mint(tenant, App::StrataRag).await.unwrap();
    assert_eq!(f.minter.mint_count(), 1);
}

#[tokio::test]
async fn a_token_inside_the_skew_is_not_usable() {
    let f = fx(true).await;
    f.minter.lock().expires_in_secs = 20; // under the 30 s skew
    let err =
        f.e.state
            .bundle_minter
            .mint(f.tenant, App::StrataRag)
            .await
            .unwrap_err();
    assert!(matches!(err, MintError::Unavailable(_)), "{err:?}");
    f.minter.lock().expires_in_secs = 3600;
    f.e.state
        .bundle_minter
        .mint(f.tenant, App::StrataRag)
        .await
        .unwrap();
}

#[tokio::test]
async fn a_401_drops_the_client_token_and_retries_once() {
    let f = fx(true).await;
    let m = &f.e.state.bundle_minter;
    m.mint(f.tenant, App::StrataRag).await.unwrap();
    assert_eq!(f.minter.lock().client_token_calls, 1);
    // Keycloak rotated its key: the cached client token is no longer valid
    f.minter.lock().valid_client_tokens.clear();
    m.mint(f.tenant, App::StrataIngest)
        .await
        .expect("retried with a fresh client token");
    assert_eq!(f.minter.lock().client_token_calls, 2);
    // a second 401 in a row is a refusal, not a loop
    f.minter.lock().reject_mints_401 = 5;
    let err = m.mint(f.tenant, App::InferenceRouter).await.unwrap_err();
    assert!(matches!(err, MintError::Unavailable(_)), "{err:?}");
    assert_eq!(
        f.minter.lock().client_token_calls,
        3,
        "one retry, then stop"
    );
}

#[tokio::test]
async fn a_mint_for_another_tenant_app_or_bundle_is_rejected() {
    let f = fx(true).await;
    let m = &f.e.state.bundle_minter;
    f.minter.lock().echo_app = Some("strata-ingest".into());
    assert!(m.mint(f.tenant, App::StrataRag).await.is_err());
    f.minter.lock().echo_app = None;
    f.minter.lock().echo_tenant = Some(Uuid::now_v7());
    assert!(m.mint(f.tenant, App::StrataRag).await.is_err());
    f.minter.lock().echo_tenant = None;
    f.minter.lock().echo_bundle = Some("other".into());
    assert!(m.mint(f.tenant, App::StrataRag).await.is_err());
    // nothing rejected was cached
    f.minter.lock().echo_bundle = None;
    let before = f.minter.mint_count();
    m.mint(f.tenant, App::StrataRag).await.unwrap();
    assert_eq!(f.minter.mint_count(), before + 1);
}

#[tokio::test]
async fn a_keycloak_outage_is_503_and_a_refusal_is_no_token() {
    let f = fx(true).await;
    f.minter.lock().token_down = true;
    let mut tx = begin_scoped(&f.e.state.db, f.tenant).await.unwrap();
    let err = token(&f.e.state, &mut tx, f.tenant, App::StrataRag)
        .await
        .unwrap_err();
    assert_eq!(err.code(), "app_licence_unavailable");
    f.minter.lock().token_down = false;
    f.minter.lock().not_in_bundle.insert("strata-rag".into());
    assert!(
        token(&f.e.state, &mut tx, f.tenant, App::StrataRag)
            .await
            .unwrap()
            .is_none()
    );
}

#[tokio::test]
async fn provisioning_ensures_the_bundle_mints_smokes_and_records_status_only() {
    let f = fx(true).await;
    let done = provision_tenant(&f.e.state, f.tenant, &actor())
        .await
        .unwrap()
        .expect("provisioned");
    assert_eq!(
        done.iter().map(|(_, p)| *p).collect::<Vec<_>>(),
        [Provisioned::Stored, Provisioned::Stored],
        "{done:?}"
    );
    // the bundle was ensured once, by the licences-admin client, before any mint
    {
        let g = lock(&f.up.mock);
        assert_eq!(g.ensure_calls.len(), 1, "{:?}", g.ensure_calls);
        assert_eq!(g.ensure_calls[0].0, f.tenant.to_string());
        assert_eq!(g.ensure_calls[0].1, "agent");
        assert_eq!(
            g.ensure_calls[0].2,
            serde_json::json!({"plans": ["standard"]})
        );
    }
    let rows = status_rows(&f).await;
    assert_eq!(rows.len(), 2);
    for (app, licence, token_id, provisioned, err) in &rows {
        assert_eq!(licence.as_deref(), Some(format!("lic-{app}").as_str()));
        assert_eq!(token_id.as_deref(), Some(format!("tok-{app}").as_str()));
        assert!(*provisioned && err.is_none(), "{app}");
    }
    // no secret column at all
    let cols: Vec<String> = sqlx::query_scalar(
        "SELECT column_name FROM information_schema.columns WHERE table_name = 'tenant_app_licence'",
    )
    .fetch_all(&f.e.owner)
    .await
    .unwrap();
    assert!(
        !cols.iter().any(|c| c.contains("token") && c != "token_id"),
        "{cols:?}"
    );
    // tokens are minted on demand
    for app in ALL {
        assert_eq!(read(&f, app).await.unwrap().expose(), GOOD);
    }
    // the negative control came first for every configured app: bogus bearer, then the tenant's
    let seen = f.smoke.lock().unwrap().seen.clone();
    assert_eq!(seen.len(), 4, "{seen:?}");
    for pair in seen.chunks(2) {
        assert_ne!(pair[0].1, GOOD);
        assert_eq!(pair[1].1, GOOD);
        assert_eq!(pair[0].0, pair[1].0);
    }
}

#[tokio::test]
async fn a_failed_smoke_records_the_error_revokes_nothing_and_drops_the_cached_token() {
    let f = fx(true).await;
    f.smoke.lock().unwrap().refuse_good = true;
    let err = provision_app(&f.e.state, f.tenant, App::StrataRag, &actor())
        .await
        .unwrap()
        .expect_err("smoke refused");
    assert_eq!(err.code, "app_smoke_failed");
    assert!(err.retry);
    assert!(!err.message.contains(GOOD));
    let rows = status_rows(&f).await;
    assert_eq!(rows.len(), 1);
    assert!(!rows[0].3, "not provisioned");
    assert!(
        rows[0]
            .4
            .as_deref()
            .unwrap()
            .starts_with("app_smoke_failed"),
        "{rows:?}"
    );
    // the shared bundle licence is never revoked
    assert!(lock(&f.up.mock).revoked.is_empty());
    assert!(
        lock(&f.up.mock)
            .calls
            .iter()
            .all(|c| !c.starts_with("revoke:"))
    );
    // the bad token was dropped from the cache: the retry mints again
    f.smoke.lock().unwrap().refuse_good = false;
    let again = provision_app(&f.e.state, f.tenant, App::StrataRag, &actor())
        .await
        .unwrap()
        .expect("retried");
    assert_eq!(again, Provisioned::Stored);
    assert_eq!(f.minter.mint_count(), 2);
    let rows = status_rows(&f).await;
    assert!(rows[0].3 && rows[0].4.is_none(), "error cleared: {rows:?}");
}

#[tokio::test]
async fn an_upstream_that_accepts_a_bogus_token_proves_nothing() {
    let f = fx(true).await;
    f.smoke.lock().unwrap().accept_all = true;
    let err = provision_app(&f.e.state, f.tenant, App::StrataIngest, &actor())
        .await
        .unwrap()
        .expect_err("not enforcing");
    assert_eq!(err.code, "app_not_enforcing");
    assert!(status_rows(&f).await.iter().all(|r| !r.3));
}

#[tokio::test]
async fn a_rerun_mints_and_ensures_nothing_more() {
    let f = fx(true).await;
    provision_tenant(&f.e.state, f.tenant, &actor())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(f.minter.mint_count(), 2);
    let again = provision_tenant(&f.e.state, f.tenant, &actor())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        again.iter().map(|(_, p)| *p).collect::<Vec<_>>(),
        [Provisioned::AlreadyStored, Provisioned::AlreadyStored],
        "{again:?}"
    );
    assert_eq!(f.minter.mint_count(), 2, "no second mint");
    assert_eq!(lock(&f.up.mock).ensure_calls.len(), 1, "no second ensure");
}

#[tokio::test]
async fn an_unconfigured_strata_is_skipped_not_minted() {
    let f = fx(false).await;
    let done = provision_tenant(&f.e.state, f.tenant, &actor())
        .await
        .unwrap()
        .unwrap();
    assert!(
        done.iter().all(|(_, p)| *p == Provisioned::NotConfigured),
        "{done:?}"
    );
    assert_eq!(f.minter.mint_count(), 0);
    assert!(status_rows(&f).await.is_empty());
}

#[tokio::test]
async fn an_app_outside_the_bundle_is_a_visible_retry() {
    let f = fx(true).await;
    f.minter.lock().not_in_bundle.insert("strata-rag".into());
    let err = provision_tenant(&f.e.state, f.tenant, &actor())
        .await
        .unwrap()
        .expect_err("not in the bundle yet");
    assert_eq!((err.code, err.retry), ("app_not_in_bundle", true));
    assert!(err.message.contains("strata-rag"), "{}", err.message);
    let rows = status_rows(&f).await;
    assert!(
        rows.iter().any(|r| r.0 == "strata-rag"
            && !r.3
            && r.4
                .as_deref()
                .is_some_and(|e| e.starts_with("app_not_in_bundle"))),
        "{rows:?}"
    );
}

#[tokio::test]
async fn a_bundle_the_tenant_does_not_hold_is_a_visible_retry() {
    let f = fx(true).await;
    f.minter.lock().no_bundle = true;
    let err = provision_app(&f.e.state, f.tenant, App::StrataRag, &actor())
        .await
        .unwrap()
        .expect_err("no bundle");
    assert_eq!((err.code, err.retry), ("bundle_not_held", true));
}

#[tokio::test]
async fn a_forbidden_ensure_is_terminal_and_recorded_before_any_mint() {
    let f = fx(true).await;
    lock(&f.up.mock).ensure_status = 403;
    let err = provision_tenant(&f.e.state, f.tenant, &actor())
        .await
        .unwrap()
        .expect_err("forbidden");
    assert_eq!((err.code, err.retry), ("bundle_ensure_forbidden", false));
    let rows = status_rows(&f).await;
    assert_eq!(
        rows.len(),
        2,
        "the refusal is recorded on every pending app: {rows:?}"
    );
    for (app, licence, _, provisioned, last_error) in &rows {
        assert!(licence.is_none() && !*provisioned, "{app}");
        let text = last_error.as_deref().expect("last_error recorded");
        assert!(text.starts_with("bundle_ensure_forbidden"), "{app}: {text}");
        assert!(text.contains("agent-licenses-admin"), "{app}: {text}");
    }
    assert_eq!(
        f.minter.mint_count(),
        0,
        "nothing minted before the ensure lands"
    );
}

#[tokio::test]
async fn a_tenant_owner_only_403_is_explained_and_recorded_on_every_pending_app() {
    let f = fx(true).await;
    {
        let mut g = lock(&f.up.mock);
        g.ensure_status = 403;
        g.ensure_error = Some("tenant_owner_only".into());
    }
    let err = provision_tenant(&f.e.state, f.tenant, &actor())
        .await
        .unwrap()
        .expect_err("owner-only refusal");
    assert_eq!((err.code, err.retry), ("bundle_ensure_forbidden", false));
    assert!(err.message.contains("tenant_owner_only"), "{}", err.message);
    assert!(
        err.message.contains("owned by another app"),
        "the refusal explains ownership: {}",
        err.message
    );
    let rows = status_rows(&f).await;
    assert_eq!(rows.len(), 2, "{rows:?}");
    for (app, licence, _, provisioned, last_error) in &rows {
        assert!(licence.is_none() && !*provisioned, "{app}");
        let text = last_error.as_deref().expect("the error is surfaced");
        assert!(text.starts_with("bundle_ensure_forbidden"), "{app}: {text}");
        assert!(text.contains("tenant_owner_only"), "{app}: {text}");
        assert!(text.contains("owned by another app"), "{app}: {text}");
    }
    assert_eq!(f.minter.mint_count(), 0, "nothing minted");
}

#[tokio::test]
async fn provision_tenant_skips_an_archived_tenant() {
    let f = fx(true).await;
    sqlx::query("UPDATE tenants SET status = 'archived', archived_at = now() WHERE id = $1")
        .bind(f.tenant)
        .execute(&f.e.owner)
        .await
        .unwrap();
    let done = provision_tenant(&f.e.state, f.tenant, &actor())
        .await
        .unwrap()
        .expect("an archived tenant is skipped, not failed");
    assert!(done.is_empty(), "{done:?}");
    assert!(lock(&f.up.mock).ensure_calls.is_empty(), "no ensure called");
    assert!(
        status_rows(&f).await.is_empty(),
        "no tenant_app_licence row written"
    );
    assert_eq!(f.minter.mint_count(), 0, "nothing minted");
}

#[tokio::test]
async fn a_timed_out_ensure_is_retried_with_a_bounded_state_and_audited() {
    use agent_api::signup::provisioning::{RECONCILE_MAX_ATTEMPTS, reconcile};

    let f = fx_extra(true, true, &[("LICENSES_ADMIN_ENSURE_TIMEOUT_MS", "100")]).await;
    lock(&f.up.mock).ensure_delay_ms = 400;
    let err = provision_tenant(&f.e.state, f.tenant, &actor())
        .await
        .unwrap()
        .expect_err("timed out");
    assert_eq!((err.code, err.retry), ("bundle_ensure_failed", true));
    assert!(err.message.contains("timed out"), "{}", err.message);
    let rows = status_rows(&f).await;
    assert_eq!(rows.len(), 2, "{rows:?}");
    for (app, licence, _, provisioned, last_error) in &rows {
        assert!(licence.is_none() && !*provisioned, "{app}");
        let text = last_error.as_deref().expect("the error is surfaced");
        assert!(
            text.starts_with("bundle_ensure_failed") && text.contains("timed out"),
            "{app}: {text}"
        );
    }
    // The backfill retry records a bounded backoff row and audits the failure.
    sqlx::query("UPDATE tenants SET licence_id = 'lic-test' WHERE id = $1")
        .bind(f.tenant)
        .execute(&f.e.owner)
        .await
        .unwrap();
    let r = reconcile(&f.e.state).await.unwrap();
    assert_eq!(r.failed, 1, "{r:?}");
    let (attempts, status, code, backed_off): (i32, String, String, bool) = sqlx::query_as(
        "SELECT attempts, status, last_error, next_attempt_at > now() \
           FROM licence_work_backoff WHERE kind = 'app_licence' AND tenant_id = $1 AND item = ''",
    )
    .bind(f.tenant)
    .fetch_one(&f.e.owner)
    .await
    .unwrap();
    assert_eq!((attempts, status.as_str()), (1, "retrying"));
    assert_eq!(code, "bundle_ensure_failed");
    assert!(backed_off, "next_attempt_at is in the future");
    let audited: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM platform_audit WHERE action = 'license.issue_failed' \
            AND subject_tenant = $1 AND details ->> 'code' = 'bundle_ensure_failed'",
    )
    .bind(f.tenant)
    .fetch_one(&f.e.owner)
    .await
    .unwrap();
    assert_eq!(
        audited, 1,
        "the operator sees the failure in the platform audit"
    );
    // Bounded: the remaining attempts reach `error`, audited once more.
    for _ in 1..RECONCILE_MAX_ATTEMPTS {
        sqlx::query(
            "UPDATE licence_work_backoff SET next_attempt_at = now() - interval '1 second' \
              WHERE kind = 'app_licence' AND tenant_id = $1 AND item = ''",
        )
        .bind(f.tenant)
        .execute(&f.e.owner)
        .await
        .unwrap();
        reconcile(&f.e.state).await.unwrap();
    }
    let (attempts, status): (i32, String) = sqlx::query_as(
        "SELECT attempts, status FROM licence_work_backoff \
          WHERE kind = 'app_licence' AND tenant_id = $1 AND item = ''",
    )
    .bind(f.tenant)
    .fetch_one(&f.e.owner)
    .await
    .unwrap();
    assert_eq!(
        (attempts, status.as_str()),
        (RECONCILE_MAX_ATTEMPTS, "error")
    );
    let audited: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM platform_audit WHERE action = 'license.issue_failed' \
            AND subject_tenant = $1 AND details ->> 'code' = 'bundle_ensure_failed'",
    )
    .bind(f.tenant)
    .fetch_one(&f.e.owner)
    .await
    .unwrap();
    assert_eq!(audited, 2, "first failure and giving up only");
}

/// Point the tenant's reconcile at the app-licence backfill: it holds its own tenant licence.
async fn licensed(f: &Fx) {
    sqlx::query("UPDATE tenants SET licence_id = 'lic-test' WHERE id = $1")
        .bind(f.tenant)
        .execute(&f.e.owner)
        .await
        .unwrap();
}

async fn on_the_work_list(f: &Fx) -> bool {
    sqlx::query_scalar("SELECT $1 IN (SELECT tenant_id FROM agent_app_licence_work(1000))")
        .bind(f.tenant)
        .fetch_one(&f.e.owner)
        .await
        .unwrap()
}

#[tokio::test]
async fn a_signup_gets_no_inference_router_licence_minted_or_recorded() {
    let f = fx(true).await;
    provision_tenant(&f.e.state, f.tenant, &actor())
        .await
        .unwrap()
        .expect("provisioned");
    let minted: Vec<String> = f
        .minter
        .lock()
        .mints
        .iter()
        .map(|(_, app, _, _)| app.clone())
        .collect();
    assert_eq!(minted, ["strata-rag", "strata-ingest"]);
    let rows = status_rows(&f).await;
    assert!(rows.iter().all(|r| r.0 != "inference-router"), "{rows:?}");
}

#[tokio::test]
async fn a_refused_gpu_app_holds_nothing_back() {
    let f = fx(true).await;
    lock(&f.up.mock).ensure_refused = vec![("inference-router".into(), "no_plan".into())];
    let done = provision_tenant(&f.e.state, f.tenant, &actor())
        .await
        .unwrap()
        .expect("a refusal of an app the signup does not need is not a failure");
    assert_eq!(
        done,
        [
            (App::StrataRag, Provisioned::Stored),
            (App::StrataIngest, Provisioned::Stored)
        ]
    );
}

#[tokio::test]
async fn a_refused_app_is_settled_as_not_granted_and_the_others_are_provisioned() {
    use agent_api::signup::provisioning::reconcile;

    let f = fx(true).await;
    licensed(&f).await;
    assert!(on_the_work_list(&f).await);
    lock(&f.up.mock).ensure_refused = vec![("strata-rag".into(), "no_plan".into())];
    let done = provision_tenant(&f.e.state, f.tenant, &actor())
        .await
        .unwrap()
        .expect("a refusal is an answer, not a failure");
    assert_eq!(
        done,
        [
            (App::StrataRag, Provisioned::NotGranted),
            (App::StrataIngest, Provisioned::Stored)
        ]
    );
    assert_eq!(
        f.minter.mint_count(),
        1,
        "nothing minted for the refused app"
    );
    let rows = status_rows(&f).await;
    let rag = rows.iter().find(|r| r.0 == "strata-rag").unwrap();
    assert!(rag.1.is_none() && !rag.3, "{rows:?}");
    assert_eq!(rag.4.as_deref(), Some("not_granted: no_plan"));
    // Settled: the backfill does not come back for it.
    assert!(!on_the_work_list(&f).await);
    let r = reconcile(&f.e.state).await.unwrap();
    assert_eq!((r.app_licences, r.failed), (0, 0), "{r:?}");
    assert_eq!(lock(&f.up.mock).ensure_calls.len(), 1, "not asked again");
}

#[tokio::test]
async fn an_ensure_conflict_without_refusals_an_outage_and_a_lost_race_stay_retryable() {
    let f = fx(true).await;
    for (status, error) in [
        (409, "ensure_in_progress"),
        (401, "unauthorized"),
        (503, "down"),
    ] {
        {
            let mut g = lock(&f.up.mock);
            g.ensure_status = status;
            g.ensure_error = Some(error.into());
        }
        let err = provision_tenant(&f.e.state, f.tenant, &actor())
            .await
            .unwrap()
            .expect_err("not an answer about an app");
        assert_eq!(
            (err.code, err.retry),
            ("bundle_ensure_failed", true),
            "{status}"
        );
        assert!(err.message.contains(error), "{}", err.message);
    }
    {
        let mut g = lock(&f.up.mock);
        g.ensure_status = 0;
        g.ensure_error = None;
        g.ensure_refused = vec![("strata-rag".into(), "lost_race".into())];
    }
    let err = provision_tenant(&f.e.state, f.tenant, &actor())
        .await
        .unwrap()
        .expect_err("a lost race is transient");
    assert_eq!((err.code, err.retry), ("bundle_ensure_failed", true));
    assert_eq!(f.minter.mint_count(), 0);
}

#[tokio::test]
async fn the_backfill_neither_revokes_nor_hands_out_an_inference_router_licence() {
    use agent_api::signup::provisioning::reconcile;

    let f = fx(true).await;
    licensed(&f).await;
    let without = Uuid::now_v7();
    insert_tenant(&f.e.owner, without, "Initech").await;
    sqlx::query("UPDATE tenants SET licence_id = 'lic-test-2' WHERE id = $1")
        .bind(without)
        .execute(&f.e.owner)
        .await
        .unwrap();
    for t in [f.tenant, without] {
        common::app_licences_held(&f.e.owner, t).await;
    }
    // `f.tenant` was given an inference-router licence before signups became BYO only.
    sqlx::query(
        "INSERT INTO tenant_app_licence (tenant_id, app_key, licence_id, token_id, provisioned_at) \
         VALUES ($1, 'inference-router', 'lic-ir', 'tok-ir', now())",
    )
    .bind(f.tenant)
    .execute(&f.e.owner)
    .await
    .unwrap();
    f.minter.grant(f.tenant, "inference-router", GOOD);

    reconcile(&f.e.state).await.unwrap();

    assert!(
        lock(&f.up.mock).ensure_calls.is_empty(),
        "neither is asked for"
    );
    assert!(lock(&f.up.mock).revoked.is_empty(), "nothing is revoked");
    let rows: Vec<(Uuid, Option<String>)> = sqlx::query_as(
        "SELECT tenant_id, licence_id FROM tenant_app_licence WHERE app_key = 'inference-router'",
    )
    .fetch_all(&f.e.owner)
    .await
    .unwrap();
    assert_eq!(rows, [(f.tenant, Some("lic-ir".to_string()))]);
    // The holder's token is still minted on demand; the other tenant has none.
    assert_eq!(read(&f, App::InferenceRouter).await.unwrap().expose(), GOOD);
    let mut tx = begin_scoped(&f.e.state.db, without).await.unwrap();
    assert!(
        token(&f.e.state, &mut tx, without, App::InferenceRouter)
            .await
            .unwrap()
            .is_none()
    );
}

/// Whether `f.tenant`'s strata-rag is recorded as refused right now.
async fn rag_refused(f: &Fx) -> bool {
    sqlx::query_scalar(
        "SELECT refused_at IS NOT NULL FROM tenant_app_licence \
          WHERE tenant_id = $1 AND app_key = 'strata-rag'",
    )
    .bind(f.tenant)
    .fetch_one(&f.e.owner)
    .await
    .unwrap()
}

/// The refusal of `f.tenant` is `hours` old.
async fn age_refusal(f: &Fx, hours: i32) {
    sqlx::query(
        "UPDATE tenant_app_licence SET refused_at = now() - make_interval(hours => $2) \
          WHERE tenant_id = $1 AND refused_at IS NOT NULL",
    )
    .bind(f.tenant)
    .bind(hours)
    .execute(&f.e.owner)
    .await
    .unwrap();
}

#[tokio::test]
async fn a_refusal_is_asked_again_a_day_later_and_a_later_grant_lands() {
    use agent_api::signup::provisioning::reconcile;

    let f = fx(true).await;
    licensed(&f).await;
    lock(&f.up.mock).ensure_refused = vec![("strata-rag".into(), "no_plan".into())];
    let first = reconcile(&f.e.state).await.unwrap();
    assert_eq!((first.app_licences, first.failed), (0, 0), "{first:?}");
    assert_eq!(lock(&f.up.mock).ensure_calls.len(), 1);

    // Settled within the day.
    age_refusal(&f, 23).await;
    assert!(!on_the_work_list(&f).await);
    reconcile(&f.e.state).await.unwrap();
    assert_eq!(lock(&f.up.mock).ensure_calls.len(), 1);

    // Asked again after a day; still refused: settled for another day, and no failure is recorded or audited.
    age_refusal(&f, 25).await;
    assert!(on_the_work_list(&f).await);
    let again = reconcile(&f.e.state).await.unwrap();
    assert_eq!((again.app_licences, again.failed), (0, 0), "{again:?}");
    assert_eq!(lock(&f.up.mock).ensure_calls.len(), 2);
    assert!(rag_refused(&f).await && !on_the_work_list(&f).await);
    let noise: i64 = sqlx::query_scalar(
        "SELECT (SELECT count(*) FROM licence_work_backoff WHERE tenant_id = $1) \
              + (SELECT count(*) FROM platform_audit \
                  WHERE action = 'license.issue_failed' AND subject_tenant = $1)",
    )
    .bind(f.tenant)
    .fetch_one(&f.e.owner)
    .await
    .unwrap();
    assert_eq!(noise, 0, "a refusal is not an error");

    // The plan was added: the next daily check provisions the app.
    lock(&f.up.mock).ensure_refused.clear();
    age_refusal(&f, 25).await;
    assert_eq!(reconcile(&f.e.state).await.unwrap().app_licences, 1);
    assert!(!rag_refused(&f).await, "the refusal is cleared");
    let rows = status_rows(&f).await;
    let rag = rows.iter().find(|r| r.0 == "strata-rag").unwrap();
    assert!(rag.3 && rag.4.is_none(), "{rows:?}");
    assert!(!on_the_work_list(&f).await);
}

#[tokio::test]
async fn a_refusal_due_again_waits_behind_a_tenant_never_answered_for() {
    let f = fx(true).await;
    licensed(&f).await;
    lock(&f.up.mock).ensure_refused = vec![("strata-rag".into(), "no_plan".into())];
    provision_tenant(&f.e.state, f.tenant, &actor())
        .await
        .unwrap()
        .expect("a refusal is an answer");
    age_refusal(&f, 25).await;
    // Younger than `f.tenant`, but nothing is known of it yet.
    let fresh = Uuid::now_v7();
    insert_tenant(&f.e.owner, fresh, "Initech").await;
    sqlx::query("UPDATE tenants SET licence_id = 'lic-test-2' WHERE id = $1")
        .bind(fresh)
        .execute(&f.e.owner)
        .await
        .unwrap();
    let work: Vec<Uuid> = sqlx::query_scalar("SELECT tenant_id FROM agent_app_licence_work(1000)")
        .fetch_all(&f.e.owner)
        .await
        .unwrap();
    let at = |t: Uuid| work.iter().position(|w| *w == t);
    assert!(at(f.tenant).is_some() && at(fresh).is_some(), "{work:?}");
    assert!(at(fresh) < at(f.tenant), "{work:?}");
}

/// The `app_licences` step of `signup`: (status, code).
async fn licences_step(f: &Fx, signup: Uuid) -> (String, Option<String>) {
    sqlx::query_as(
        "SELECT status, code FROM signup_provisioning_steps WHERE signup_id = $1 AND step = 'app_licences'",
    )
    .bind(signup)
    .fetch_one(&f.e.owner)
    .await
    .unwrap()
}

/// An approved signup whose strata-rag licences refused, and the tenant it founded (`f.tenant` from here on).
async fn refused_signup(f: &mut Fx) -> Uuid {
    lock(&f.up.mock).ensure_refused = vec![("strata-rag".into(), "no_plan".into())];
    // The tenant's id is only known after the approval, so the first run cannot mint for strata-ingest.
    let client = "agent-signup-intake";
    let (s, b) = common::send(
        &f.e.app,
        common::json(
            "POST",
            "/api/signup-approvals/intake",
            Some(&common::service(client, &[client], &[client])),
            serde_json::json!({"email": "ann@globex.example", "name": "Ann", "source": "web"}),
        ),
    )
    .await;
    assert_eq!(s, StatusCode::ACCEPTED, "{b}");
    let id: Uuid = sqlx::query_scalar(
        "SELECT id FROM signup_approvals WHERE email = 'ann@globex.example' AND status = 'pending'",
    )
    .fetch_one(&f.e.owner)
    .await
    .unwrap();
    let (s, b) = common::send(
        &f.e.app,
        common::json(
            "POST",
            &format!("/api/signup-approvals/{id}/approve"),
            Some(&common::super_admin()),
            serde_json::json!({"residency": "eu"}),
        ),
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{b}");
    f.tenant = b["tenant"]["id"].as_str().unwrap().parse().unwrap();
    for app in ALL {
        f.minter.grant(f.tenant, app.key(), GOOD);
    }
    sqlx::query(
        "UPDATE signup_provisioning_steps SET next_attempt_at = now(), lease_until = NULL \
          WHERE signup_id = $1 AND status = 'pending'",
    )
    .bind(id)
    .execute(&f.e.owner)
    .await
    .unwrap();
    let sg = f.e.state.signup.clone().expect("signup is on");
    agent_api::signup::provisioning::run(&f.e.state, &sg, id)
        .await
        .unwrap();
    id
}

async fn operator_retry(f: &Fx, signup: Uuid) -> serde_json::Value {
    let (s, b) = common::send(
        &f.e.app,
        common::json(
            "POST",
            &format!("/api/signup-approvals/{signup}/retry"),
            Some(&common::super_admin()),
            serde_json::json!({}),
        ),
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{b}");
    b
}

#[tokio::test]
async fn the_operators_retry_asks_for_a_refused_app_at_once() {
    let mut f = fx_extra(true, true, &[(SIGNUP_ENABLED, "true")]).await;
    let id = refused_signup(&mut f).await;
    let skipped = (
        "skipped".to_string(),
        Some("licences_not_granted".to_string()),
    );
    assert_eq!(
        licences_step(&f, id).await,
        skipped,
        "complete, and visible"
    );
    assert!(rag_refused(&f).await);

    // Still refused: the step stays as it is.
    let b = operator_retry(&f, id).await;
    assert_eq!(b["requeued"], serde_json::json!(["app_licences"]));
    assert_eq!(licences_step(&f, id).await, skipped);

    // The plan was added a minute ago: Retry does not wait for the daily check.
    lock(&f.up.mock).ensure_refused.clear();
    operator_retry(&f, id).await;
    assert_eq!(licences_step(&f, id).await, ("ok".to_string(), None));
    assert!(!rag_refused(&f).await);
    assert_eq!(
        operator_retry(&f, id).await["requeued"],
        serde_json::json!([])
    );
}

#[tokio::test]
async fn the_daily_check_settles_the_signups_step_too() {
    use agent_api::signup::provisioning::reconcile;

    let mut f = fx_extra(true, true, &[(SIGNUP_ENABLED, "true")]).await;
    let id = refused_signup(&mut f).await;
    assert_eq!(licences_step(&f, id).await.0, "skipped");
    lock(&f.up.mock).ensure_refused.clear();
    age_refusal(&f, 25).await;
    reconcile(&f.e.state).await.unwrap();
    assert!(!rag_refused(&f).await);
    assert_eq!(licences_step(&f, id).await, ("ok".to_string(), None));
}

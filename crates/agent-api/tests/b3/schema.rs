//! B3 schema (the surviving knowledge/provider tables and 0300 tenant-service registry): RLS, the `tenant_isolation`
//! policy, the tenant default and the grants of every B3 table (pattern tests/b2_schema.rs), tenant isolation, and
//! the CHECKs. Each B3 task appends its tables to [`B3_TABLES`] and its CHECK cases below. Real Postgres 19 (one
//! container for this binary, a fresh database per test).
use crate::common;

use crate::common::classes::{Class, class_of};
use crate::common::{insert_tenant, sqlstate};
use agent_api::tenancy::begin_scoped;
use uuid::Uuid;

const ALL: &[&str] = &["SELECT", "INSERT", "UPDATE", "DELETE"];

/// Every B3 table and the table privileges `agent_app` holds on it (plan B3 §4).
const B3_TABLES: &[(&str, &[&str])] = &[
    // 0300 (BYO tenant-services v1): sealed tokens are write-only service rows
    ("tenant_service_endpoint", ALL),
    // 0302: the surviving slot push/observation baseline (migrated from provider_slot_remote)
    ("tenant_service_slot_state", ALL),
    // 0052 (T5)
    ("knowledge_store", ALL),
    ("knowledge_upload", ALL),
    // 0053 (T7)
    ("source", ALL),
    ("source_run", &["SELECT", "INSERT", "UPDATE"]),
    // 0054 (T10)
    ("job_knowledge_kind", ALL),
    ("platform_pack", ALL),
    // 0122 (T11): a reply's grounding is written once with it; ratings are upserted, never deleted
    ("answer_grounding", &["SELECT", "INSERT"]),
    ("answer_feedback", &["SELECT", "INSERT", "UPDATE"]),
    // 0056 (T4a)
    ("store_generation", ALL),
    ("job_embedding_pin", ALL),
    ("model_change", ALL),
    ("model_change_job", ALL),
];

/// One row of `pg_policies` for a table.
#[derive(Debug, PartialEq, sqlx::FromRow)]
struct Policy {
    name: String,
    permissive: String,
    cmd: String,
    qual: Option<String>,
    with_check: Option<String>,
}

#[tokio::test]
async fn every_b3_table_has_rls_policy_default_and_grants() {
    let e = common::env().await;
    // B1's `jobs` (0033) is the reference: every B3 table copies its policy and tenant default exactly.
    let (ref_qual, ref_check): (String, String) = sqlx::query_as(
        "SELECT qual, with_check FROM pg_policies \
          WHERE schemaname = 'public' AND tablename::text = 'jobs' AND policyname::text = 'tenant_isolation'",
    )
    .fetch_one(&e.owner)
    .await
    .unwrap();
    let ref_default: String = sqlx::query_scalar(
        "SELECT pg_get_expr(d.adbin, d.adrelid) FROM pg_attrdef d \
           JOIN pg_attribute a ON a.attrelid = d.adrelid AND a.attnum = d.adnum \
          WHERE d.adrelid = 'public.jobs'::regclass AND a.attname::text = 'tenant_id'",
    )
    .fetch_one(&e.owner)
    .await
    .unwrap();
    let want_policy = [Policy {
        name: "tenant_isolation".to_string(),
        permissive: "PERMISSIVE".to_string(),
        cmd: "ALL".to_string(),
        qual: Some(ref_qual),
        with_check: Some(ref_check),
    }];
    let mut problems = Vec::new();
    for &(t, privs) in B3_TABLES {
        if class_of(t) != Some(Class::Tenant) {
            problems.push(format!("{t}: not Class::Tenant in tests/common/classes.rs"));
        }
        let (rls, force): (bool, bool) = sqlx::query_as(
            "SELECT relrowsecurity, relforcerowsecurity FROM pg_class WHERE oid = ('public.' || $1)::regclass",
        )
        .bind(t)
        .fetch_one(&e.owner)
        .await
        .unwrap();
        if !rls || force {
            problems.push(format!(
                "{t}: rls={rls} force={force}, want RLS on, not forced"
            ));
        }
        let policies: Vec<Policy> = sqlx::query_as(
            "SELECT policyname::text AS name, permissive, cmd, qual, with_check FROM pg_policies \
                  WHERE schemaname = 'public' AND tablename::text = $1 ORDER BY 1",
        )
        .bind(t)
        .fetch_all(&e.owner)
        .await
        .unwrap();
        if policies != want_policy {
            problems.push(format!(
                "{t}: policies {policies:?}, want exactly {want_policy:?}"
            ));
        }
        let tenant_col: Option<(bool, Option<String>)> = sqlx::query_as(
            "SELECT a.attnotnull, pg_get_expr(d.adbin, d.adrelid) \
               FROM pg_attribute a \
               LEFT JOIN pg_attrdef d ON d.adrelid = a.attrelid AND d.adnum = a.attnum \
              WHERE a.attrelid = ('public.' || $1)::regclass AND a.attname::text = 'tenant_id' \
                AND NOT a.attisdropped",
        )
        .bind(t)
        .fetch_optional(&e.owner)
        .await
        .unwrap();
        if tenant_col != Some((true, Some(ref_default.clone()))) {
            problems.push(format!(
                "{t}: tenant_id {tenant_col:?}, want NOT NULL DEFAULT {ref_default}"
            ));
        }
        for p in ["SELECT", "INSERT", "UPDATE", "DELETE"] {
            for role in ["agent_app", "agent_platform"] {
                let has: bool = sqlx::query_scalar(
                    "SELECT has_table_privilege($1::text::name, 'public.' || $2, $3)",
                )
                .bind(role)
                .bind(t)
                .bind(p)
                .fetch_one(&e.owner)
                .await
                .unwrap();
                let want = role == "agent_app" && privs.contains(&p);
                if has != want {
                    problems.push(format!("{t}: {role} {p} is {has}, want {want}"));
                }
            }
        }
    }
    assert!(problems.is_empty(), "{problems:#?}");
}

#[tokio::test]
async fn tenants_platform_owned_defaults_false() {
    let e = common::env().await;
    let t = Uuid::new_v4();
    insert_tenant(&e.owner, t, &format!("B3 schema {t}")).await;
    let owned: bool = sqlx::query_scalar("SELECT platform_owned FROM tenants WHERE id = $1")
        .bind(t)
        .fetch_one(&e.owner)
        .await
        .unwrap();
    assert!(!owned);
}

/// One `knowledge_store` row as the owner; the insert's result.
async fn insert_store(
    e: &common::TestEnv,
    tenant: Uuid,
    key: &str,
    kind: &str,
    region: &str,
    parent: Option<Uuid>,
) -> Result<Uuid, sqlx::Error> {
    let id = Uuid::new_v4();
    sqlx::query(
        "INSERT INTO knowledge_store (tenant_id, id, key, label, parent_id, kind, region, updated_by) \
         VALUES ($1, $2, $3, 'Label', $4, $5, $6, 'test')",
    )
    .bind(tenant)
    .bind(id)
    .bind(key)
    .bind(parent)
    .bind(kind)
    .bind(region)
    .execute(&e.owner)
    .await
    .map(|_| id)
}

#[tokio::test]
async fn knowledge_store_checks_reject_bad_rows() {
    let e = common::env().await;
    let (t, other) = (Uuid::new_v4(), Uuid::new_v4());
    insert_tenant(&e.owner, t, &format!("B3 ks {t}")).await;
    insert_tenant(&e.owner, other, &format!("B3 ks other {other}")).await;
    let root = insert_store(&e, t, "faq", "group", "eu", None)
        .await
        .unwrap();
    insert_store(&e, t, "faq.policy", "leaf", "us", Some(root))
        .await
        .unwrap();
    for (key, kind, region, parent, want) in [
        ("Bad Key", "leaf", "eu", None, "23514"),
        ("x", "leaf", "eu", None, "23514"),
        ("ok.key", "folder", "eu", None, "23514"),
        ("ok.key", "leaf", "asia", None, "23514"),
        ("faq", "leaf", "eu", None, "23505"),
        // a parent of another tenant is no parent
        ("ok.key2", "leaf", "eu", Some(Uuid::new_v4()), "23503"),
    ] {
        let err = insert_store(&e, t, key, kind, region, parent)
            .await
            .unwrap_err();
        assert_eq!(
            sqlstate(&err).as_deref(),
            Some(want),
            "{key} {kind} {region}: {err}"
        );
    }
    let cross = insert_store(&e, other, "child", "leaf", "eu", Some(root))
        .await
        .unwrap_err();
    assert_eq!(sqlstate(&cross).as_deref(), Some("23503"), "{cross}");
    // tenant isolation
    let mut tx = begin_scoped(&e.state.db, other).await.unwrap();
    let seen: i64 = sqlx::query_scalar("SELECT count(*) FROM knowledge_store")
        .fetch_one(&mut *tx)
        .await
        .unwrap();
    assert_eq!(
        seen, 0,
        "agent_app in another tenant sees none of the stores"
    );
}

/// One `source` row of `tenant` as the owner; the insert's result.
#[allow(clippy::too_many_arguments)]
async fn insert_source(
    e: &common::TestEnv,
    tenant: Uuid,
    job: Uuid,
    store: Uuid,
    name: &str,
    kind: &str,
    language: &str,
    sealed: Option<&str>,
) -> Result<Uuid, sqlx::Error> {
    let id = Uuid::new_v4();
    sqlx::query(
        "INSERT INTO source (tenant_id, job_id, id, name, type, target_store_id, language, credentials_sealed, \
                             credentials_fpr, credentials_updated_at, updated_by) \
         VALUES ($1, $2, $3, $4, $5, $6, $7, $8, \
                 CASE WHEN $8::text IS NULL THEN NULL ELSE 'abcd1234' END, \
                 CASE WHEN $8::text IS NULL THEN NULL ELSE now() END, 'test')",
    )
    .bind(tenant)
    .bind(job)
    .bind(id)
    .bind(name)
    .bind(kind)
    .bind(store)
    .bind(language)
    .bind(sealed)
    .execute(&e.owner)
    .await
    .map(|_| id)
}

/// One `source_run` row as the owner; the insert's result.
async fn insert_run(
    e: &common::TestEnv,
    tenant: Uuid,
    job: Uuid,
    source: Uuid,
    status: &str,
    finished: bool,
) -> Result<sqlx::postgres::PgQueryResult, sqlx::Error> {
    sqlx::query(
        "INSERT INTO source_run (tenant_id, job_id, id, source_id, status, finished_at, started_by) \
         VALUES ($1, $2, $3, $4, $5, CASE WHEN $6 THEN now() END, 'test')",
    )
    .bind(tenant)
    .bind(job)
    .bind(Uuid::new_v4())
    .bind(source)
    .bind(status)
    .bind(finished)
    .execute(&e.owner)
    .await
}

#[tokio::test]
async fn source_checks_reject_bad_rows() {
    let e = common::env().await;
    let (t, other) = (Uuid::new_v4(), Uuid::new_v4());
    insert_tenant(&e.owner, t, &format!("B3 src {t}")).await;
    insert_tenant(&e.owner, other, &format!("B3 src other {other}")).await;
    let job: Uuid = sqlx::query_scalar(
        "INSERT INTO jobs (tenant_id, key, label, pins, created_by) VALUES ($1, 'support', 'Support', '[]', 'test') \
         RETURNING id",
    )
    .bind(t)
    .fetch_one(&e.owner)
    .await
    .unwrap();
    let store = insert_store(&e, t, "faq.sources", "leaf", "eu", None)
        .await
        .unwrap();
    let src = insert_source(&e, t, job, store, "Help centre", "website", "nl", None)
        .await
        .unwrap();
    insert_source(
        &e,
        t,
        job,
        store,
        "Promos",
        "api",
        "en-GB",
        Some("v2:k1:abc"),
    )
    .await
    .unwrap();
    for (name, kind, language, sealed, want) in [
        ("Feed", "rss", "nl", None, "23514"),
        ("Feed", "api", "Dutch", None, "23514"),
        ("Feed", "api", "nl", Some("plain-key"), "23514"),
        ("", "api", "nl", None, "23514"),
        // one name per job
        ("Help centre", "file", "nl", None, "23505"),
    ] {
        let err = insert_source(&e, t, job, store, name, kind, language, sealed)
            .await
            .unwrap_err();
        assert_eq!(
            sqlstate(&err).as_deref(),
            Some(want),
            "{name} {kind} {language}: {err}"
        );
    }
    // a store or job of another tenant is no target
    let cross = insert_source(&e, other, job, store, "Sneak", "file", "nl", None)
        .await
        .unwrap_err();
    assert_eq!(sqlstate(&cross).as_deref(), Some("23503"), "{cross}");
    // at most one running run per source; a finished run needs finished_at
    insert_run(&e, t, job, src, "running", false).await.unwrap();
    let second = insert_run(&e, t, job, src, "running", false)
        .await
        .unwrap_err();
    assert_eq!(sqlstate(&second).as_deref(), Some("23505"), "{second}");
    insert_run(&e, t, job, src, "completed", true)
        .await
        .unwrap();
    let open = insert_run(&e, t, job, src, "failed", false)
        .await
        .unwrap_err();
    assert_eq!(sqlstate(&open).as_deref(), Some("23514"), "{open}");
    // deleting the source deletes its runs
    sqlx::query("DELETE FROM source WHERE id = $1")
        .bind(src)
        .execute(&e.owner)
        .await
        .unwrap();
    let left: i64 = sqlx::query_scalar("SELECT count(*) FROM source_run WHERE source_id = $1")
        .bind(src)
        .fetch_one(&e.owner)
        .await
        .unwrap();
    assert_eq!(left, 0);
    // tenant isolation
    let mut tx = begin_scoped(&e.state.db, other).await.unwrap();
    let seen: i64 = sqlx::query_scalar("SELECT count(*) FROM source")
        .fetch_one(&mut *tx)
        .await
        .unwrap();
    assert_eq!(
        seen, 0,
        "agent_app in another tenant sees none of the sources"
    );
}

/// One `store_generation` row as the owner; the insert's result.
async fn insert_generation(
    e: &common::TestEnv,
    tenant: Uuid,
    store: Uuid,
    build: &str,
    state: &str,
    strata: Option<Uuid>,
    source: Option<Uuid>,
) -> Result<Uuid, sqlx::Error> {
    let id = Uuid::new_v4();
    sqlx::query(
        "INSERT INTO store_generation (tenant_id, id, store_id, strata_store_id, embed, build, state, source_id, \
                                       created_by) \
         VALUES ($1, $2, $3, $4, $5, $6, $7, $8, 'test')",
    )
    .bind(tenant)
    .bind(id)
    .bind(store)
    .bind(strata)
    .bind(format!("e-{id}"))
    .bind(build)
    .bind(state)
    .bind(source)
    .execute(&e.owner)
    .await
    .map(|_| id)
}

#[tokio::test]
async fn generation_and_model_change_checks_reject_bad_rows() {
    let e = common::env().await;
    let (t, other) = (Uuid::new_v4(), Uuid::new_v4());
    insert_tenant(&e.owner, t, &format!("B3 gen {t}")).await;
    insert_tenant(&e.owner, other, &format!("B3 gen other {other}")).await;
    let kb = insert_store(&e, t, "kb", "leaf", "eu", None).await.unwrap();
    let first = insert_generation(&e, t, kb, "initial", "ready", None, None)
        .await
        .unwrap();
    for (build, state, strata, source, want) in [
        // one initial generation per store
        ("initial", "ready", None, None, "23505"),
        // an initial generation is the store's own binding
        ("initial", "ready", Some(Uuid::new_v4()), None, "23514"),
        // a rebuild names its source, and a ready one its strata root
        ("reembed", "building", None, None, "23514"),
        ("reembed", "ready", None, Some(first), "23514"),
        (
            "rebuilt",
            "ready",
            Some(Uuid::new_v4()),
            Some(first),
            "23514",
        ),
        ("copy", "done", Some(Uuid::new_v4()), Some(first), "23514"),
    ] {
        let err = insert_generation(&e, t, kb, build, state, strata, source)
            .await
            .unwrap_err();
        assert_eq!(
            sqlstate(&err).as_deref(),
            Some(want),
            "{build} {state}: {err}"
        );
    }
    insert_generation(&e, t, kb, "copy", "building", None, Some(first))
        .await
        .unwrap();
    // a model change's rebuild follows its slot, and the model moves
    for (slot, from, to, rebuild) in [
        ("embed", "a", "b", "copy"),
        ("ocr", "a", "b", "reembed"),
        ("chat", "a", "a", "copy"),
        ("search", "a", "b", "copy"),
    ] {
        let err = sqlx::query(
            "INSERT INTO model_change (tenant_id, id, scope, slot, from_model, to_model, rebuild, created_by) \
             VALUES ($1, $2, 'tenant', $3, $4, $5, $6, 'test')",
        )
        .bind(t)
        .bind(Uuid::new_v4())
        .bind(slot)
        .bind(from)
        .bind(to)
        .bind(rebuild)
        .execute(&e.owner)
        .await
        .unwrap_err();
        assert_eq!(
            sqlstate(&err).as_deref(),
            Some("23514"),
            "{slot} {rebuild}: {err}"
        );
    }
    // tenant isolation
    let mut tx = begin_scoped(&e.state.db, other).await.unwrap();
    let seen: i64 = sqlx::query_scalar("SELECT count(*) FROM store_generation")
        .fetch_one(&mut *tx)
        .await
        .unwrap();
    assert_eq!(
        seen, 0,
        "agent_app in another tenant sees none of the generations"
    );
}

/// One `tenant_service_endpoint` row; the insert's result.
#[allow(clippy::too_many_arguments)]
async fn insert_endpoint(
    e: &common::TestEnv,
    tenant: Uuid,
    service: &str,
    token: Option<(&str, Option<&str>, Option<&str>)>,
    settings: &str,
) -> Result<Uuid, sqlx::Error> {
    let id = Uuid::new_v4();
    let (sealed, fpr, aad) = match token {
        Some((sealed, fpr, aad)) => (Some(sealed), fpr, aad),
        None => (None, None, None),
    };
    sqlx::query(
        "INSERT INTO tenant_service_endpoint (tenant_id, service, id, provider, api_format, destination_url, \
                                               model, token_sealed, token_fpr, token_aad, settings, updated_by) \
         VALUES ($1, $2, $3, 'acme', 'openai_chat', 'https://api.example.com/v1', 'm', $4, $5, $6, \
                 $7::jsonb, 'test')",
    )
    .bind(tenant)
    .bind(service)
    .bind(id)
    .bind(sealed)
    .bind(fpr)
    .bind(aad)
    .bind(settings)
    .execute(&e.owner)
    .await
    .map(|_| id)
}

#[tokio::test]
async fn tenant_service_endpoint_and_slot_state_checks_and_isolation() {
    let e = common::env().await;
    let (t, other) = (Uuid::new_v4(), Uuid::new_v4());
    insert_tenant(&e.owner, t, &format!("B3 services {t}")).await;
    insert_tenant(&e.owner, other, &format!("B3 services other {other}")).await;
    let aad = format!("{t}:service_token:{t}");
    let ok = insert_endpoint(
        &e,
        t,
        "llm_small",
        Some(("v2:p1:abc", Some("abcd1234"), Some(aad.as_str()))),
        "{}",
    )
    .await
    .unwrap();
    for (service, token, settings, want) in [
        ("not_a_service", None, "{}", "23514"),
        ("llm_small", None, "{}", "23505"),
        (
            "llm_medium",
            Some(("sk-plaintext", Some("abcd1234"), Some(aad.as_str()))),
            "{}",
            "23514",
        ),
        ("embedding", Some(("v2:p1:abc", None, None)), "{}", "23514"),
        (
            "reranker",
            Some(("v2:p1:abc", Some("ABCD1234"), Some(aad.as_str()))),
            "{}",
            "23514",
        ),
        ("ocr", None, "[]", "23514"),
    ] {
        let err = insert_endpoint(&e, t, service, token, settings)
            .await
            .unwrap_err();
        assert_eq!(
            sqlstate(&err).as_deref(),
            Some(want),
            "{service} {token:?} {settings}: {err}"
        );
    }
    let bad_version = sqlx::query(
        "UPDATE tenant_service_endpoint SET version = 0 WHERE tenant_id = $1 AND id = $2",
    )
    .bind(t)
    .bind(ok)
    .execute(&e.owner)
    .await
    .unwrap_err();
    assert_eq!(
        sqlstate(&bad_version).as_deref(),
        Some("23514"),
        "{bad_version}"
    );

    // Rewritten KEK counter counts the surviving endpoint tokens.
    let counts: Vec<(String, String, i64)> = sqlx::query_as(
        "SELECT purpose, kid, sealed FROM agent_credential_kek_counts() WHERE purpose = 'service_token'",
    )
    .fetch_all(&e.owner)
    .await
    .unwrap();
    assert_eq!(counts, vec![("service_token".into(), "p1".into(), 1)]);

    // The surviving slot baseline has the same RLS/default/grants and refuses malformed rows.
    sqlx::query(
        "INSERT INTO tenant_service_slot_state (tenant_id, slot, pushed_version, pushed_fpr, observed_fpr, \
                                                observed, observed_at) \
         VALUES ($1, 'embed', 1, 'abcd1234abcd1234', 'abcd1234abcd1234', '{\"source\":\"tenant\"}'::jsonb, now())",
    )
    .bind(t)
    .execute(&e.owner)
    .await
    .unwrap();
    for (slot, version, sealed, aad, want) in [
        ("audio", 1, None::<&str>, None::<&str>, "23514"),
        ("chat", -1, None::<&str>, None::<&str>, "23514"),
        ("chat", 0, Some("v2:p1:abc"), None, "23514"),
    ] {
        let err = sqlx::query(
            "INSERT INTO tenant_service_slot_state (tenant_id, slot, pushed_version, pushed_key_sealed, \
                                                    pushed_key_aad) VALUES ($1, $2, $3, $4, $5)",
        )
        .bind(t)
        .bind(slot)
        .bind(version)
        .bind(sealed)
        .bind(aad)
        .execute(&e.owner)
        .await
        .unwrap_err();
        assert_eq!(
            sqlstate(&err).as_deref(),
            Some(want),
            "{slot} {version}: {err}"
        );
    }

    // Tenant isolation: another tenant sees none and cannot insert into these tables.
    let mut tx = begin_scoped(&e.state.db, other).await.unwrap();
    let seen: (i64, i64) = sqlx::query_as(
        "SELECT (SELECT count(*) FROM tenant_service_endpoint), \
                (SELECT count(*) FROM tenant_service_slot_state)",
    )
    .fetch_one(&mut *tx)
    .await
    .unwrap();
    assert_eq!(seen, (0, 0));
    tx.rollback().await.unwrap();
    let mut tx = begin_scoped(&e.state.db, other).await.unwrap();
    let sneak = sqlx::query(
        "INSERT INTO tenant_service_endpoint (tenant_id, service, id, updated_by) \
         VALUES ($1, 'llm_small', $2, 'test')",
    )
    .bind(t)
    .bind(Uuid::new_v4())
    .execute(&mut *tx)
    .await
    .unwrap_err();
    assert_eq!(sqlstate(&sneak).as_deref(), Some("42501"), "{sneak}");
    tx.rollback().await.unwrap();
    let mut tx = begin_scoped(&e.state.db, other).await.unwrap();
    let sneak_state =
        sqlx::query("INSERT INTO tenant_service_slot_state (tenant_id, slot) VALUES ($1, 'embed')")
            .bind(t)
            .execute(&mut *tx)
            .await
            .unwrap_err();
    assert_eq!(
        sqlstate(&sneak_state).as_deref(),
        Some("42501"),
        "{sneak_state}"
    );
    tx.rollback().await.unwrap();
}

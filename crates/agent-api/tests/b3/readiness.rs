//! B3 T12: the `providers` and `knowledge` readiness contributors (crate::knowledge::readiness; plan B3 T12, D67/D68/D93,
//! §0 R9/R10/R11): `slot_not_deployed` blocking per required W5 slot on the job's pinned model set, the go-live
//! gaps `key_required` (a tokenless `llm_small` service row), `knowledge_unbound`, `store_unbound`,
//! `knowledge_pack_unavailable` and `knowledge_coverage_gap`, each read in the design checked.
//! Real Postgres 18 (one container for this binary, a fresh database per test); every fact is local state, so no
//! strata fake runs.
use crate::common;

use crate::common::design_contract::{self, ContractJob};
use crate::common::{TestEnv, get, insert_user, person, send};
use agent_api::design;
use agent_api::job_design::readiness::{GATES_NO_PROVIDER, GatesReadiness};
use agent_api::knowledge::readiness::{KnowledgeReadiness, ProvidersReadiness};
use agent_api::readiness::{
    self, AreaKey, AreaStatus, Assessed, Assessment, Blocks, ReadOf, ReadinessContributor,
    ReadinessGap, ReadinessStatus,
};
use agent_api::release::bundle::Requires;
use axum::http::StatusCode;
use serde_json::json;
use uuid::Uuid;

struct W {
    e: TestEnv,
    f: ContractJob,
}

/// A fresh tenant with one job (seed template v4), its baseline taken before any fixture row below is written.
async fn world() -> W {
    let e = common::env_with(common::services::with_keys).await;
    let f = design_contract::new_job(&e).await;
    // These tests exercise the missing-service readiness path: start from an empty registry.
    sqlx::query("DELETE FROM tenant_service_endpoint WHERE tenant_id = $1")
        .bind(f.tenant)
        .execute(&e.owner)
        .await
        .unwrap();
    let w = W { e, f };
    let st = &w.e.state;
    let mut tx = w.f.job.begin(&st.db).await.unwrap();
    design::ensure_job(&mut tx, &st.design, &w.f.job_ref())
        .await
        .unwrap();
    tx.commit().await.unwrap();
    w
}

fn requires(slots: &[&str]) -> Requires {
    Requires {
        slots: slots.iter().map(|s| s.to_string()).collect(),
        routes: Vec::new(),
        test_routes: Vec::new(),
    }
}

fn keys(gaps: &[ReadinessGap]) -> Vec<String> {
    gaps.iter().map(|g| g.key.clone()).collect()
}

fn find<'g>(gaps: &'g [ReadinessGap], key: &str) -> &'g ReadinessGap {
    gaps.iter()
        .find(|g| g.key == key)
        .unwrap_or_else(|| panic!("no gap {key} in {:?}", keys(gaps)))
}

fn slots_of(a: &Assessment) -> Vec<String> {
    a.blocking
        .iter()
        .map(|m| format!("{}.{}", m.dependency, m.slot))
        .collect()
}

impl W {
    fn tenant(&self) -> Uuid {
        self.f.tenant
    }

    /// One contributor's assessment of the job (`of`), the checked bundle requiring `slots`.
    async fn assess(&self, area: AreaKey, of: ReadOf, slots: &[&str]) -> Assessment {
        let st = &self.e.state;
        let jr = self.f.job_ref();
        let slot_blocks = agent_api::services::load_slot_blocks(&st.db, self.f.tenant)
            .await
            .unwrap();
        let mut tx = self.f.job.begin(&st.db).await.unwrap();
        let mut checked = readiness::checked(&mut tx, st.compiler.as_ref(), &jr, of)
            .await
            .unwrap();
        checked.requires = requires(slots);
        let cx = checked.cx_with_slot_blocks(&st.design, st.compiler.as_ref(), Some(&slot_blocks));
        let a = match area {
            AreaKey::Providers => ProvidersReadiness.assess(&mut tx, &cx).await,
            _ => KnowledgeReadiness.assess(&mut tx, &cx).await,
        }
        .unwrap();
        tx.commit().await.unwrap();
        a
    }

    /// The production registry (`AppState.readiness` = `readiness::registry()`) over the same check.
    async fn engine(&self, of: ReadOf, slots: &[&str]) -> Assessed {
        let st = &self.e.state;
        let jr = self.f.job_ref();
        let slot_blocks = agent_api::services::load_slot_blocks(&st.db, self.f.tenant)
            .await
            .unwrap();
        let mut tx = self.f.job.begin(&st.db).await.unwrap();
        let mut checked = readiness::checked(&mut tx, st.compiler.as_ref(), &jr, of)
            .await
            .unwrap();
        checked.requires = requires(slots);
        let cx = checked.cx_with_slot_blocks(&st.design, st.compiler.as_ref(), Some(&slot_blocks));
        let a = st.readiness.assess(&mut tx, &cx).await.unwrap();
        tx.commit().await.unwrap();
        a
    }

    /// The publish gate of the production registry (approve-with-apply: no release named).
    async fn gate(&self, of: ReadOf, slots: &[&str]) -> Result<(), (StatusCode, &'static str)> {
        let st = &self.e.state;
        let jr = self.f.job_ref();
        let slot_blocks = agent_api::services::load_slot_blocks(&st.db, self.f.tenant)
            .await
            .unwrap();
        let mut tx = self.f.job.begin(&st.db).await.unwrap();
        let mut checked = readiness::checked(&mut tx, st.compiler.as_ref(), &jr, of)
            .await
            .unwrap();
        checked.requires = requires(slots);
        let cx = checked.cx_with_slot_blocks(&st.design, st.compiler.as_ref(), Some(&slot_blocks));
        let out = st.readiness.gate(&mut tx, &cx, None).await;
        tx.rollback().await.unwrap();
        out.map_err(|e| e.status_and_code())
    }

    /// What strata last reported for `slot` (`tenant_service_slot_state.observed`).
    async fn observe(&self, slot: &str, source: &str) {
        sqlx::query(
            "INSERT INTO tenant_service_slot_state (tenant_id, slot, observed_fpr, observed, observed_at) \
             VALUES ($1, $2, 'none', $3, now()) \
             ON CONFLICT (tenant_id, slot) DO UPDATE \
                SET observed = EXCLUDED.observed, observed_fpr = EXCLUDED.observed_fpr, \
                    observed_at = EXCLUDED.observed_at",
        )
        .bind(self.tenant())
        .bind(slot)
        .bind(json!({ "source": source }))
        .execute(&self.e.owner)
        .await
        .unwrap();
    }

    /// Register a canonical tenant service with a destination and model.
    async fn configure(&self, service: &str, model: &str) {
        sqlx::query(
            "INSERT INTO tenant_service_endpoint \
                (tenant_id, service, id, provider, api_format, destination_url, model, updated_by) \
             VALUES ($1, $2, $3, 'openai_compatible', 'openai_chat', 'https://p.example/v1', $4, 't12') \
             ON CONFLICT (tenant_id, service) DO UPDATE \
                SET destination_url = EXCLUDED.destination_url, model = EXCLUDED.model, \
                    updated_at = clock_timestamp(), updated_by = EXCLUDED.updated_by",
        )
        .bind(self.tenant())
        .bind(service)
        .bind(Uuid::new_v4())
        .bind(model)
        .execute(&self.e.owner)
        .await
        .unwrap();
    }

    async fn remove(&self, service: &str) {
        sqlx::query("DELETE FROM tenant_service_endpoint WHERE tenant_id = $1 AND service = $2")
            .bind(self.tenant())
            .bind(service)
            .execute(&self.e.owner)
            .await
            .unwrap();
    }

    /// A knowledge store of the tenant (`kind` leaf | group); returns its id.
    async fn store(
        &self,
        key: &str,
        kind: &str,
        parent: Option<Uuid>,
        strata: Option<Uuid>,
    ) -> Uuid {
        let id = Uuid::new_v4();
        sqlx::query(
            "INSERT INTO knowledge_store (tenant_id, id, key, label, parent_id, kind, strata_store_id, region, \
                                          updated_by) \
             VALUES ($1, $2, $3, $3, $4, $5, $6, 'eu', 't12')",
        )
        .bind(self.tenant())
        .bind(id)
        .bind(key)
        .bind(parent)
        .bind(kind)
        .bind(strata)
        .execute(&self.e.owner)
        .await
        .unwrap();
        id
    }

    /// A working knowledge kind of the job (the draft), written after the baseline.
    async fn kind(&self, kind: &str, required: bool, store: Option<&str>, packs: &[&str]) {
        let packs: Vec<String> = packs.iter().map(|p| p.to_string()).collect();
        sqlx::query(
            "INSERT INTO job_knowledge_kind (tenant_id, job_id, stage, kind, required, description, origin, \
                                             store_path, packs, updated_by) \
             VALUES ($1, $2, 't12', $3, $4, 'Returns policy.', 'base', $5, $6, 't12')",
        )
        .bind(self.tenant())
        .bind(self.f.job.job_id)
        .bind(kind)
        .bind(required)
        .bind(store)
        .bind(packs)
        .execute(&self.e.owner)
        .await
        .unwrap();
    }

    /// A cached platform pack (`platform_pack`, the tenant's last listing).
    async fn pack(&self, key: &str, version: i32, listed: bool, unreadable: bool) {
        sqlx::query(
            "INSERT INTO platform_pack (tenant_id, pack_key, version, root_id, listed, unreadable_at) \
             VALUES ($1, $2, $3, $4, $5, CASE WHEN $6 THEN now() END)",
        )
        .bind(self.tenant())
        .bind(key)
        .bind(version)
        .bind(Uuid::new_v4())
        .bind(listed)
        .bind(unreadable)
        .execute(&self.e.owner)
        .await
        .unwrap();
    }

    /// One cached leaf of pack `key@version` (`platform_pack_leaf`): the pin can be searched.
    async fn pack_leaf(&self, key: &str, version: i32) {
        sqlx::query(
            "INSERT INTO platform_pack_leaf (tenant_id, pack_key, version, leaf_id, path) \
             VALUES ($1, $2, $3, $4, '{}')",
        )
        .bind(self.tenant())
        .bind(key)
        .bind(version)
        .bind(Uuid::new_v4())
        .execute(&self.e.owner)
        .await
        .unwrap();
    }

    /// The `initial` generation of root store `store`, running `embed` (`None` = the deployment default).
    async fn generation(&self, store: Uuid, embed: Option<&str>) {
        sqlx::query(
            "INSERT INTO store_generation (tenant_id, id, store_id, embed, build, state, created_by) \
             VALUES ($1, gen_random_uuid(), $2, $3, 'initial', 'ready', 't12')",
        )
        .bind(self.tenant())
        .bind(store)
        .bind(embed)
        .execute(&self.e.owner)
        .await
        .unwrap();
    }

    /// The tenant's `llm_small` (`qualify`) service row at an HTTPS endpoint; the token is cleared when `keyed`
    /// is false (readiness reads only whether one is stored). Returns the row id.
    async fn bind_qualify(&self, keyed: bool) -> Uuid {
        let id = common::services::llm_small(
            &self.e,
            self.tenant(),
            "https://llm.example/v1",
            "m1",
            "sk-t12",
        )
        .await;
        if !keyed {
            common::services::clear_token(&self.e, self.tenant(), "llm_small").await;
        }
        id
    }

    async fn platform_owned(&self) {
        sqlx::query("UPDATE tenants SET platform_owned = true WHERE id = $1")
            .bind(self.tenant())
            .execute(&self.e.owner)
            .await
            .unwrap();
    }

    fn kinds_href(&self) -> String {
        format!("/admin/jobs/{}/knowledge-kinds", self.f.job.job_key)
    }
}

fn dor(a: &Assessment, key: &str) -> (ReadinessStatus, String) {
    let s = a
        .steps
        .iter()
        .find(|s| s.key == key)
        .unwrap_or_else(|| panic!("no step {key}"));
    (s.status, s.detail.clone())
}

// ---- providers ------------------------------------------------------------------------------------------------------

/// A required slot blocks only when strata reported it `unconfigured` and no complete tenant service row exists;
/// an optional slot (`transcribe`) never blocks even when unconfigured.
#[tokio::test]
async fn missing_required_slot_is_blocking_slot_not_deployed() {
    let w = world().await;
    for slot in ["embed", "ocr", "transcribe"] {
        w.observe(slot, "unconfigured").await;
    }
    w.configure("llm_medium", "chat-model").await;
    let slots = [
        "strata_rag.embed",
        "strata_rag.chat",
        "strata_ingest.ocr",
        "strata_ingest.transcribe",
    ];
    let a = w.assess(AreaKey::Providers, ReadOf::Draft, &slots).await;
    assert_eq!(slots_of(&a), ["strata_rag.embed", "strata_ingest.ocr"]);
    let embed = &a.blocking[0];
    assert_eq!(embed.href, "/admin/services");
    assert_eq!(embed.detail, "W5 slot strata_rag.embed has no deployment");
    assert_eq!(a.blocking[1].href, "/admin/services");
    assert_eq!(a.area.status, AreaStatus::Gap);
    assert_eq!((a.area.ready, a.area.total), (2, 4));
    assert_eq!(
        a.area.summary,
        "Missing: strata_rag.embed, strata_ingest.ocr"
    );
    assert_eq!(
        dor(&a, "dor_slots"),
        (
            ReadinessStatus::Missing,
            "Missing: strata_rag.embed, strata_ingest.ocr".to_string()
        )
    );

    // configuring the embedding service clears its blocking item for every design (tenant-wide registry)
    w.configure("embedding", "e-1").await;
    let draft = w.assess(AreaKey::Providers, ReadOf::Draft, &slots).await;
    assert_eq!(slots_of(&draft), ["strata_ingest.ocr"]);
    let live = w.assess(AreaKey::Providers, ReadOf::Release, &slots).await;
    assert_eq!(slots_of(&live), ["strata_ingest.ocr"]);

    // the production registry refuses the publish on it
    assert_eq!(
        w.gate(ReadOf::Draft, &["strata_ingest.ocr"]).await,
        Err((StatusCode::CONFLICT, "release_not_ready"))
    );
    assert_eq!(w.gate(ReadOf::Draft, &["strata_rag.embed"]).await, Ok(()));
}

#[tokio::test]
async fn configured_services_count_as_deployed() {
    let w = world().await;
    w.configure("embedding", "e-1").await;
    w.configure("llm_medium", "chat-model").await;
    w.configure("reranker", "r-1").await;
    let slots = ["strata_rag.embed", "strata_rag.chat", "strata_rag.rerank"];
    let a = w.assess(AreaKey::Providers, ReadOf::Draft, &slots).await;
    assert!(a.blocking.is_empty(), "{:?}", slots_of(&a));
    assert_eq!(
        dor(&a, "dor_slots"),
        (ReadinessStatus::Done, "3 slots deployed".to_string())
    );
    // a slot no service holds is never deployed (fail loud, not silently passed)
    let a = w
        .assess(AreaKey::Providers, ReadOf::Draft, &["strata_rag.ocr"])
        .await;
    assert_eq!(slots_of(&a), ["strata_rag.ocr"]);
}

/// With no observation the deployment default is assumed: `default` and `tenant` sources count as deployed too.
#[tokio::test]
async fn deployment_default_counts_as_deployed() {
    let w = world().await;
    w.observe("embed", "default").await;
    w.observe("chat", "tenant").await;
    let slots = ["strata_rag.embed", "strata_rag.chat", "strata_rag.rerank"];
    let a = w.assess(AreaKey::Providers, ReadOf::Draft, &slots).await;
    assert!(a.blocking.is_empty(), "{:?}", slots_of(&a));
    assert_eq!(
        dor(&a, "dor_slots"),
        (ReadinessStatus::Done, "3 slots deployed".to_string())
    );
    // a slot no service holds is never deployed (fail loud, not silently passed)
    let a = w
        .assess(AreaKey::Providers, ReadOf::Draft, &["strata_rag.ocr"])
        .await;
    assert_eq!(slots_of(&a), ["strata_rag.ocr"]);
}

/// A tenant service row with a missing destination URL or model is not a deployment; completing it clears the slot
/// even when strata last reported it `unconfigured`.
#[tokio::test]
async fn incomplete_service_row_is_not_deployed() {
    let w = world().await;
    w.observe("embed", "unconfigured").await;
    sqlx::query(
        "INSERT INTO tenant_service_endpoint (tenant_id, service, id, updated_by) \
         VALUES ($1, 'embedding', $2, 't12')",
    )
    .bind(w.tenant())
    .bind(Uuid::new_v4())
    .execute(&w.e.owner)
    .await
    .unwrap();
    let a = w
        .assess(AreaKey::Providers, ReadOf::Draft, &["strata_rag.embed"])
        .await;
    assert_eq!(slots_of(&a), ["strata_rag.embed"]);

    sqlx::query(
        "UPDATE tenant_service_endpoint SET destination_url = 'https://p.example/v1' \
          WHERE tenant_id = $1 AND service = 'embedding'",
    )
    .bind(w.tenant())
    .execute(&w.e.owner)
    .await
    .unwrap();
    let a = w
        .assess(AreaKey::Providers, ReadOf::Draft, &["strata_rag.embed"])
        .await;
    assert_eq!(slots_of(&a), ["strata_rag.embed"]);

    w.configure("embedding", "e-1").await;
    let a = w
        .assess(AreaKey::Providers, ReadOf::Draft, &["strata_rag.embed"])
        .await;
    assert!(a.blocking.is_empty(), "{:?}", slots_of(&a));
}

/// A complete row whose destination slot sync skips is never pushed to strata: it does not count as deployed
/// when strata reports the slot `unconfigured` (the deployment default governs and observed state decides).
#[tokio::test]
async fn skipped_destination_complete_row_is_not_deployed() {
    let w = world().await;
    w.observe("embed", "unconfigured").await;
    w.configure("embedding", "e-1").await;
    sqlx::query(
        "UPDATE tenant_service_endpoint SET destination_url = 'https://10.0.0.5/v1' \
          WHERE tenant_id = $1 AND service = 'embedding'",
    )
    .bind(w.tenant())
    .execute(&w.e.owner)
    .await
    .unwrap();
    let a = w
        .assess(AreaKey::Providers, ReadOf::Draft, &["strata_rag.embed"])
        .await;
    assert_eq!(slots_of(&a), ["strata_rag.embed"]);
    assert_eq!(
        dor(&a, "dor_slots"),
        (
            ReadinessStatus::Missing,
            "Missing: strata_rag.embed".to_string()
        )
    );
    assert_eq!(a.area.status, AreaStatus::Gap);

    // The skipped row is never pushed, so strata's observed default is deployed.
    w.observe("embed", "default").await;
    let a = w
        .assess(AreaKey::Providers, ReadOf::Draft, &["strata_rag.embed"])
        .await;
    assert!(a.blocking.is_empty(), "{:?}", slots_of(&a));
}

#[tokio::test]
async fn platform_owned_tenant_is_not_exempt_from_slot_deployment() {
    let w = world().await;
    w.observe("embed", "unconfigured").await;
    w.observe("vision", "unconfigured").await;
    let slots = ["strata_rag.embed", "strata_ingest.vision"];
    let before = w.assess(AreaKey::Providers, ReadOf::Draft, &slots).await;
    assert_eq!(slots_of(&before), slots, "a customer tenant is blocked");
    w.platform_owned().await;
    let a = w.assess(AreaKey::Providers, ReadOf::Draft, &slots).await;
    assert_eq!(
        slots_of(&a),
        slots,
        "BYO has no platform exemption: an undeployed slot still blocks"
    );
    assert!(a.go_live.is_empty(), "{:?}", keys(&a.go_live));
    assert_eq!(a.area.status, AreaStatus::Gap);
}

#[tokio::test]
async fn readiness_reads_pinned_model_set_not_tenant_slot() {
    let w = world().await;
    let root = w.store("kb", "group", None, None).await;
    w.store("policy", "leaf", Some(root), Some(Uuid::new_v4()))
        .await;
    w.generation(root, None).await;
    w.kind("returns", true, Some("kb/policy"), &[]).await;
    w.observe("embed", "unconfigured").await;
    // the tenant registers an embedding model now, but the job's pinned generation was built on the default
    w.configure("embedding", "e-tenant").await;
    let a = w
        .assess(AreaKey::Providers, ReadOf::Draft, &["strata_rag.embed"])
        .await;
    assert_eq!(slots_of(&a), ["strata_rag.embed"]);

    // the pinned generation runs a model and the tenant service row is gone: deployed
    sqlx::query("UPDATE store_generation SET embed = 'e-1' WHERE store_id = $1")
        .bind(root)
        .execute(&w.e.owner)
        .await
        .unwrap();
    w.remove("embedding").await;
    let a = w
        .assess(AreaKey::Providers, ReadOf::Draft, &["strata_rag.embed"])
        .await;
    assert!(a.blocking.is_empty(), "{:?}", slots_of(&a));
}

/// A pinned generation whose field for a required slot is null runs the deployment default: the slot is deployed
/// unless strata last reported it `unconfigured` (an absent observation counts as the deployment default).
#[tokio::test]
async fn pinned_generation_default_slot_follows_observed_source() {
    let w = world().await;
    let root = w.store("kb", "group", None, None).await;
    w.store("policy", "leaf", Some(root), Some(Uuid::new_v4()))
        .await;
    w.generation(root, None).await;
    w.kind("returns", true, Some("kb/policy"), &[]).await;

    // no observation yet: the deployment default counts as deployed
    let a = w
        .assess(AreaKey::Providers, ReadOf::Draft, &["strata_rag.embed"])
        .await;
    assert!(a.blocking.is_empty(), "{:?}", slots_of(&a));

    // observed default and tenant registrations count as deployed
    for source in ["default", "tenant"] {
        w.observe("embed", source).await;
        let a = w
            .assess(AreaKey::Providers, ReadOf::Draft, &["strata_rag.embed"])
            .await;
        assert!(a.blocking.is_empty(), "{source}: {:?}", slots_of(&a));
    }

    // observed unconfigured is missing
    w.observe("embed", "unconfigured").await;
    let a = w
        .assess(AreaKey::Providers, ReadOf::Draft, &["strata_rag.embed"])
        .await;
    assert_eq!(slots_of(&a), ["strata_rag.embed"]);
    assert_eq!(
        dor(&a, "dor_slots"),
        (
            ReadinessStatus::Missing,
            "Missing: strata_rag.embed".to_string()
        )
    );
}

/// An absent `llm_small` service row is no gap (the tenant simply has no model configured); a row with its token
/// stored leaves the board clean too.
#[tokio::test]
async fn unbound_qualify_is_no_gap() {
    let w = world().await;
    let a = w.assess(AreaKey::Providers, ReadOf::Draft, &[]).await;
    assert!(a.go_live.is_empty(), "{:?}", keys(&a.go_live));
    assert!(a.blocking.is_empty());
    assert_eq!(a.area.status, AreaStatus::Ok);

    w.bind_qualify(true).await;
    let a = w.assess(AreaKey::Providers, ReadOf::Draft, &[]).await;
    assert!(a.go_live.is_empty(), "{:?}", keys(&a.go_live));
    assert_eq!(a.area.status, AreaStatus::Ok);
}

/// The tenant's `llm_small` row has no stored token: readiness reports the go-live gap `key_required:llm_small`
/// (not a block); storing the token clears it.
#[tokio::test]
async fn key_required_when_qualify_service_has_no_token() {
    let w = world().await;
    w.bind_qualify(false).await;
    let a = w.assess(AreaKey::Providers, ReadOf::Draft, &[]).await;
    assert_eq!(keys(&a.go_live), ["key_required:llm_small"]);
    let g = find(&a.go_live, "key_required:llm_small");
    assert_eq!(g.area, AreaKey::Providers);
    assert_eq!(g.subject, "qualify");
    assert_eq!(g.title, "Turn qualification has no token");
    assert_eq!(
        g.why,
        "llm_small: token required. Until a token is stored, Turn qualification calls cannot run."
    );
    assert_eq!(g.fix_label, "Store the service token");
    assert_eq!(g.href, "/admin/services");
    assert!(a.blocking.is_empty());
    assert_eq!(a.area.status, AreaStatus::Warn);

    w.bind_qualify(true).await;
    let a = w.assess(AreaKey::Providers, ReadOf::Draft, &[]).await;
    assert!(a.go_live.is_empty(), "{:?}", keys(&a.go_live));
    assert_eq!(a.area.status, AreaStatus::Ok);
}

// ---- knowledge ------------------------------------------------------------------------------------------------------

/// The blocking knowledge items (D110, KH T8) of an assessment: `slot`s.
fn unbound(a: &Assessment) -> Vec<String> {
    a.blocking.iter().map(|m| m.slot.clone()).collect()
}

/// The contract job's one department (its template's default selection).
const CS: &str = "industry_dept/retail/customer_service";

#[tokio::test]
async fn knowledge_unbound_required_kind_without_store() {
    let w = world().await;
    w.kind("returns", true, None, &[]).await;
    w.kind("faq_optional", false, None, &[]).await;
    let a = w.assess(AreaKey::Knowledge, ReadOf::Draft, &[]).await;
    // D110 (KH T8): blocking, per department; never a go-live warning
    assert_eq!(unbound(&a), [format!("{CS}:t12|returns")]);
    let m = &a.blocking[0];
    assert_eq!(m.dependency, "knowledge");
    assert_eq!(
        m.detail,
        format!(
            "Required knowledge kind returns (T12 stage) of department {CS} has no knowledge: bind it to a store or \
             pin a platform pack."
        )
    );
    assert_eq!(m.href, w.kinds_href());
    assert!(!keys(&a.go_live).iter().any(|k| k.contains("t12:returns")));
    assert_eq!(a.area.status, AreaStatus::Gap);
    let (status, detail) = dor(&a, "dor_knowledge");
    assert_eq!(status, ReadinessStatus::Missing);
    assert!(detail.contains("returns (T12)"), "{detail}");
    assert!(!detail.contains("faq_optional"), "{detail}");
    assert_eq!(
        w.gate(ReadOf::Draft, &[]).await,
        Err((StatusCode::CONFLICT, "release_not_ready"))
    );
}

#[tokio::test]
async fn knowledge_reads_the_design_checked_not_the_working_rows() {
    let w = world().await;
    w.kind("returns", true, None, &[]).await;
    let draft = w.assess(AreaKey::Knowledge, ReadOf::Draft, &[]).await;
    assert!(unbound(&draft).contains(&format!("{CS}:t12|returns")));
    // the live design is the baseline, taken before the kind existed
    let live = w.assess(AreaKey::Knowledge, ReadOf::Release, &[]).await;
    assert!(
        !unbound(&live).iter().any(|k| k.contains(":t12|")),
        "{:?}",
        unbound(&live)
    );
}

#[tokio::test]
async fn required_kind_with_pack_only_is_bound() {
    let w = world().await;
    w.pack("base", 1, true, false).await;
    w.pack_leaf("base", 1).await;
    w.kind("returns", true, None, &["base@1"]).await;
    let a = w.assess(AreaKey::Knowledge, ReadOf::Draft, &[]).await;
    let ks = keys(&a.go_live);
    assert!(!ks.iter().any(|k| k.contains("t12:returns")), "{ks:?}");
    assert!(!ks.iter().any(|k| k.contains("base@1")), "{ks:?}");
    assert!(unbound(&a).is_empty(), "{:?}", unbound(&a));
}

#[tokio::test]
async fn unlisted_pin_is_go_live_gap_knowledge_pack_unavailable() {
    let w = world().await;
    w.pack("base", 1, false, false).await;
    // optional: the pin gap is the subject here (a required kind with nothing to search blocks, KH T8)
    w.kind("returns", false, None, &["base@1"]).await;
    let a = w.assess(AreaKey::Knowledge, ReadOf::Draft, &[]).await;
    let g = find(&a.go_live, "knowledge_pack_unavailable:base@1");
    assert_eq!(g.subject, "base@1");
    assert_eq!(g.title, "Platform pack base@1 is unavailable");
    assert!(
        g.why.contains("retired, excluded or deleted — re-pin"),
        "{}",
        g.why
    );
    assert!(g.why.contains("returns (T12)"), "{}", g.why);
    assert_eq!(g.fix_label, "Re-pin base");
    assert!(
        !keys(&a.go_live).iter().any(|k| k.contains("t12:returns")),
        "a pin gap, not an unbound kind"
    );
    let (status, _) = dor(&a, "dor_knowledge");
    assert_eq!(status, ReadinessStatus::Missing);
    // through the engine: a go-live gap, never a blocking item
    let ev = w.engine(ReadOf::Draft, &[]).await;
    assert!(ev.missing.is_empty(), "{:?}", ev.missing);
    let g = find(&ev.go_live, "knowledge_pack_unavailable:base@1");
    assert_eq!((g.blocks, g.area), (Blocks::GoLive, AreaKey::Knowledge));
    assert_eq!(w.gate(ReadOf::Draft, &[]).await, Ok(()));
}

#[tokio::test]
async fn unreadable_pin_is_gap() {
    let w = world().await;
    w.pack("base", 1, true, true).await;
    w.kind("returns", false, None, &["base@1"]).await;
    let a = w.assess(AreaKey::Knowledge, ReadOf::Draft, &[]).await;
    let g = find(&a.go_live, "knowledge_pack_unavailable:base@1");
    assert!(g.why.contains("could not be read"), "{}", g.why);
}

#[tokio::test]
async fn unknown_pin_without_cache_row_is_gap() {
    let w = world().await;
    w.kind("returns", true, None, &["industry/retail@2"]).await;
    let a = w.assess(AreaKey::Knowledge, ReadOf::Draft, &[]).await;
    let g = find(&a.go_live, "knowledge_pack_unavailable:industry/retail@2");
    assert!(g.why.contains("never listed"), "{}", g.why);
    assert_eq!(g.fix_label, "Re-pin industry/retail");
}

#[tokio::test]
async fn listed_pin_no_gap() {
    let w = world().await;
    w.pack("base", 1, true, false).await;
    w.pack("base", 2, false, false).await;
    w.kind("returns", true, None, &["base@1"]).await;
    let a = w.assess(AreaKey::Knowledge, ReadOf::Draft, &[]).await;
    let ks = keys(&a.go_live);
    assert!(
        !ks.iter()
            .any(|k| k.starts_with("knowledge_pack_unavailable:")),
        "{ks:?}"
    );
}

#[tokio::test]
async fn store_unbound_is_bound_leaf_without_strata_store() {
    let w = world().await;
    let root = w.store("kb", "group", None, None).await;
    let leaf = w.store("policy", "leaf", Some(root), None).await;
    w.kind("returns", false, Some("kb/policy"), &[]).await;
    w.kind("warranty", false, Some("kb/gone"), &[]).await;
    let a = w.assess(AreaKey::Knowledge, ReadOf::Draft, &[]).await;
    let g = find(&a.go_live, "store_unbound:t12:returns");
    assert_eq!(
        g.title,
        "returns is bound to kb/policy, which has no knowledge store (T12 stage)"
    );
    find(&a.go_live, "store_unbound:t12:warranty");
    assert!(a.blocking.is_empty());

    sqlx::query("UPDATE knowledge_store SET strata_store_id = $2 WHERE id = $1")
        .bind(leaf)
        .bind(Uuid::new_v4())
        .execute(&w.e.owner)
        .await
        .unwrap();
    let a = w.assess(AreaKey::Knowledge, ReadOf::Draft, &[]).await;
    let ks = keys(&a.go_live);
    assert!(
        !ks.contains(&"store_unbound:t12:returns".to_string()),
        "{ks:?}"
    );
    assert!(
        ks.contains(&"store_unbound:t12:warranty".to_string()),
        "{ks:?}"
    );
}

#[tokio::test]
async fn knowledge_coverage_gap_is_warning_never_blocking() {
    let w = world().await;
    sqlx::query("UPDATE jobs SET languages = ARRAY['en', 'nl'] WHERE id = $1")
        .bind(w.f.job.job_id)
        .execute(&w.e.owner)
        .await
        .unwrap();
    let root = w.store("kb", "group", None, None).await;
    let leaf = w
        .store("policy", "leaf", Some(root), Some(Uuid::new_v4()))
        .await;
    sqlx::query(
        "INSERT INTO knowledge_upload (tenant_id, id, store_id, language, files, created_by) \
         VALUES ($1, $2, $3, 'en', '[{\"name\": \"returns.pdf\"}]', 't12')",
    )
    .bind(w.tenant())
    .bind(Uuid::new_v4())
    .bind(leaf)
    .execute(&w.e.owner)
    .await
    .unwrap();
    w.kind("returns", true, Some("kb/policy"), &[]).await;
    let a = w.assess(AreaKey::Knowledge, ReadOf::Draft, &[]).await;
    let g = find(&a.go_live, "knowledge_coverage_gap:t12:returns");
    assert_eq!(g.title, "returns has no documents in nl (T12 stage)");
    assert!(a.blocking.is_empty());
    let ev = w.engine(ReadOf::Draft, &[]).await;
    assert!(ev.missing.is_empty(), "{:?}", ev.missing);
    assert_eq!(
        find(&ev.go_live, "knowledge_coverage_gap:t12:returns").blocks,
        Blocks::GoLive
    );
    assert_eq!(w.gate(ReadOf::Draft, &[]).await, Ok(()));

    // a document in nl closes the gap
    sqlx::query(
        "INSERT INTO knowledge_upload (tenant_id, id, store_id, language, files, created_by) \
         VALUES ($1, $2, $3, 'nl', '[{\"name\": \"retour.pdf\"}]', 't12')",
    )
    .bind(w.tenant())
    .bind(Uuid::new_v4())
    .bind(leaf)
    .execute(&w.e.owner)
    .await
    .unwrap();
    let a = w.assess(AreaKey::Knowledge, ReadOf::Draft, &[]).await;
    assert!(
        !keys(&a.go_live).contains(&"knowledge_coverage_gap:t12:returns".to_string()),
        "{:?}",
        keys(&a.go_live)
    );
}

/// @verify=TSAF.2.1: BYO has no platform-owned exemption: a platform-owned tenant with no
/// `decision_model` row is unbound for the gates area.
#[tokio::test]
async fn platform_owned_without_decision_model_is_unbound_for_gates() {
    let e = common::env_with(common::services::with_keys).await;
    let f = crate::b5::support::new_job(&e).await;
    sqlx::query(
        "DELETE FROM tenant_service_endpoint WHERE tenant_id = $1 AND service = 'decision_model'",
    )
    .bind(f.tenant)
    .execute(&e.owner)
    .await
    .unwrap();
    sqlx::query("UPDATE tenants SET platform_owned = true WHERE id = $1")
        .bind(f.tenant)
        .execute(&e.owner)
        .await
        .unwrap();
    let a = gates_assessment(&e, &f).await;
    assert!(a.area.total > 0, "{:?}", a.area);
    let gap = a
        .go_live
        .iter()
        .find(|g| g.key == "gates_provider")
        .unwrap_or_else(|| panic!("no gates_provider gap in {:?}", keys(&a.go_live)));
    assert_eq!(gap.cause.as_deref(), Some(GATES_NO_PROVIDER));
    assert!(a.blocking.is_empty());

    // A real decision_model row (destination + model) binds the gate provider for the same tenant.
    w_configure_decision_model(&e, f.tenant).await;
    let a = gates_assessment(&e, &f).await;
    assert!(
        !a.go_live.iter().any(|g| g.key == "gates_provider"),
        "the gates binding is satisfied: {:?}",
        keys(&a.go_live)
    );
}

async fn gates_assessment(e: &TestEnv, f: &ContractJob) -> Assessment {
    let st = &e.state;
    let jr = f.job_ref();
    let mut tx = f.job.begin(&st.db).await.unwrap();
    let checked = readiness::checked(&mut tx, st.compiler.as_ref(), &jr, ReadOf::Draft)
        .await
        .unwrap();
    let cx = checked.cx(&st.design, st.compiler.as_ref());
    let a = GatesReadiness.assess(&mut tx, &cx).await.unwrap();
    tx.commit().await.unwrap();
    a
}

async fn w_configure_decision_model(e: &TestEnv, tenant: Uuid) {
    sqlx::query(
        "INSERT INTO tenant_service_endpoint \
            (tenant_id, service, id, provider, api_format, destination_url, model, updated_by) \
         VALUES ($1, 'decision_model', $2, 'laya', 'systemone_jev', \
                 'https://laya.example', 'jev-latest', 't12') \
         ON CONFLICT (tenant_id, service) DO UPDATE \
            SET destination_url = EXCLUDED.destination_url, model = EXCLUDED.model, \
                updated_at = clock_timestamp(), updated_by = EXCLUDED.updated_by",
    )
    .bind(tenant)
    .bind(Uuid::new_v4())
    .execute(&e.owner)
    .await
    .unwrap();
}

// ---- registration ---------------------------------------------------------------------------------------------------

#[tokio::test]
async fn contributors_are_registered_in_the_production_registry() {
    let areas = readiness::registry().areas();
    assert!(areas.contains(&AreaKey::Providers), "{areas:?}");
    assert!(areas.contains(&AreaKey::Knowledge), "{areas:?}");

    let w = world().await;
    let sub = format!("u-t12-obs-{}", w.tenant().simple());
    insert_user(&w.e.owner, &sub, w.tenant(), "tenant_user").await;
    let (s, b) = send(
        &w.e.app,
        get(
            &format!("/api/jobs/{}/readiness/board?of=draft", w.f.job.job_key),
            Some(&person(&sub, &[])),
        ),
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{b}");
    for key in ["providers", "knowledge"] {
        let a = b["areas"]
            .as_array()
            .unwrap()
            .iter()
            .find(|a| a["key"] == key)
            .unwrap_or_else(|| panic!("area {key}: {b}"))
            .clone();
        assert_ne!(a["summary"], "Not checked yet", "{a}");
        assert_ne!(a["status"], "todo", "{a}");
    }
}

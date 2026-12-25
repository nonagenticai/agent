//! The durable release cut worker (migration 0259; owner decision 2026-12-01).
//!
//! `POST /api/jobs/{job}/releases` used to run the pack refresh and the whole compile inside the request: on a big
//! base that outlives Cloudflare's 100 s origin cap, so the console and the proof saw a 504 while the cut itself
//! succeeded. The route now inserts a `release_cut` row and answers 202; this worker runs the same
//! [`crate::release::approve::approve`] the handler ran, and commits the release and the cut row in ONE transaction,
//! so a cut is never half-recorded.
//!
//! Concurrency and durability:
//! - One active cut per job (the partial unique index); the worker claims a cut with [`crate::lease`]'s owner id and
//!   renews every [`HEARTBEAT`], so a restarted pod's cut is reclaimed when the lease lapses ([`TTL_SECS`]).
//! - The claim locks the row through the approve transaction (`FOR UPDATE`), so a reclaim cannot compile a second
//!   release while a finalize is committing; a lost lease makes the finalize update affect zero rows and the whole
//!   transaction rolls back.
//! - One compile at a time per process ([`SLOTS`]); replicas run their cuts in parallel, serialised per job by the
//!   index.
//! - Failure is first-class: the API error is stored (`code`, `message`, `status`, any `blocking`/`violations`) and
//!   the console shows it; a retry is a fresh POST.
use std::time::Duration;

use serde_json::{Map, Value, json};
use sqlx::PgPool;
use tokio::task::JoinHandle;
use uuid::Uuid;

use crate::audit::{Actor, Event};
use crate::auth::{Caller, RoleSet, TenantStatus};
use crate::design::{self, JobRef};
use crate::error::ApiError;
use crate::release::approve::{self, ApproveInput};
use crate::release::summary;
use crate::state::AppState;
use crate::tenancy::{self, JobCtx, TenantCtx};

/// How long one claim holds a cut. The worker renews every [`HEARTBEAT`]; a crashed pod's cut is reclaimed after
/// this at most.
const TTL_SECS: i32 = 120;
const HEARTBEAT: Duration = Duration::from_secs(30);
const SWEEP_EVERY: Duration = Duration::from_secs(15);
/// One compile at a time per process (the compile is CPU-heavy); replicas work in parallel under the lease.
static SLOTS: tokio::sync::Semaphore = tokio::sync::Semaphore::const_new(1);

/// The boot/sweep loop: fail cuts that spent all attempts, then run every open cut no live replica holds. The first
/// pass runs at boot, so a restart resumes a cut immediately.
pub fn spawn(st: AppState) -> JoinHandle<()> {
    tokio::spawn(async move {
        loop {
            sweep(&st).await;
            tokio::time::sleep(SWEEP_EVERY).await;
        }
    })
}

/// Run one cut now. The route calls this after its insert commits; the sweep calls it for leftovers.
pub fn kick(st: &AppState, id: Uuid, tenant: Uuid) {
    let st = st.clone();
    tokio::spawn(async move { run_leased(&st, id, tenant).await });
}

async fn sweep(st: &AppState) {
    match sqlx::query_scalar::<_, i32>("SELECT release_cut_expire()")
        .fetch_one(&st.db)
        .await
    {
        Ok(n) if n > 0 => tracing::warn!(cuts = n, "release_cut_attempts_exhausted"),
        Ok(_) => {}
        Err(e) => tracing::warn!(error = %e, "release_cut_expire_failed"),
    }
    let open: Result<Vec<(Uuid, Uuid)>, sqlx::Error> =
        sqlx::query_as("SELECT id, tenant_id FROM release_cut_open()")
            .fetch_all(&st.db)
            .await;
    match open {
        Ok(rows) => {
            for (id, tenant) in rows {
                kick(st, id, tenant);
            }
        }
        Err(e) => tracing::warn!(error = %e, "release_cut_open_failed"),
    }
}

/// Claim (one attempt), run, and always release. Any error is stored on the row as the cut's failure.
async fn run_leased(st: &AppState, id: Uuid, tenant: Uuid) {
    let Ok(permit) = SLOTS.acquire().await else {
        return;
    };
    let owner = crate::lease::owner().to_string();
    let claimed: Result<bool, sqlx::Error> =
        sqlx::query_scalar("SELECT release_cut_claim($1, $2, $3)")
            .bind(id)
            .bind(&owner)
            .bind(TTL_SECS)
            .fetch_one(&st.db)
            .await;
    match claimed {
        Ok(true) => {}
        Ok(false) => return,
        Err(e) => {
            tracing::warn!(cut = %id, error = %e, "release_cut_claim_failed");
            return;
        }
    }
    let heartbeat = heartbeat(st.db.clone(), id, owner.clone());
    let outcome = run_claimed(st, id, tenant, &owner).await;
    heartbeat.abort();
    if let Err(e) = outcome {
        fail(st, tenant, id, &owner, &e).await;
    }
    if let Err(e) = sqlx::query("SELECT release_cut_release($1, $2)")
        .bind(id)
        .bind(&owner)
        .execute(&st.db)
        .await
    {
        tracing::warn!(cut = %id, error = %e, "release_cut_release_failed");
    }
    drop(permit);
}

fn heartbeat(db: PgPool, id: Uuid, owner: String) -> JoinHandle<()> {
    tokio::spawn(async move {
        loop {
            tokio::time::sleep(HEARTBEAT).await;
            match sqlx::query_scalar::<_, bool>("SELECT release_cut_renew($1, $2, $3)")
                .bind(id)
                .bind(&owner)
                .bind(TTL_SECS)
                .fetch_one(&db)
                .await
            {
                Ok(true) => {}
                Ok(false) => {
                    tracing::warn!(cut = %id, "release_cut_lease_lost");
                    return;
                }
                Err(e) => tracing::warn!(cut = %id, error = %e, "release_cut_renew_failed"),
            }
        }
    })
}

/// The cut itself, as the requester (rebuilt from the stored `requested_by`), phases preparing → compiling.
async fn run_claimed(st: &AppState, id: Uuid, tenant: Uuid, owner: &str) -> Result<(), ApiError> {
    let row = {
        let mut tx = tenancy::begin_scoped(&st.db, tenant).await?;
        let row: Option<(Uuid, String, Value, Value)> = sqlx::query_as(
            "SELECT job_id, job_key, requested_by, input FROM release_cut WHERE id = $1",
        )
        .bind(id)
        .fetch_optional(&mut *tx)
        .await?;
        tx.commit().await?;
        row
    };
    let Some((job_id, job_key, requested_by, stored_input)) = row else {
        return Ok(());
    };
    let input: ApproveInput = serde_json::from_value(stored_input)
        .map_err(|e| ApiError::Internal(anyhow::anyhow!("release_cut.input is unreadable: {e}")))?;
    let field = |k: &str| {
        requested_by
            .get(k)
            .and_then(Value::as_str)
            .map(str::to_owned)
    };
    let sub = field("sub").unwrap_or_else(|| "release-cut".to_string());
    let platform = requested_by
        .get("platform")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let caller = Caller {
        sub: sub.clone(),
        actor: field("actor").unwrap_or_else(|| sub.clone()),
        home: None,
        super_admin: false,
        session: "release-cut".into(),
        verified_email: None,
    };
    let t = TenantCtx::new(
        tenant,
        TenantStatus::Active,
        RoleSet::of(&[] as &[crate::auth::Role]),
        None,
        caller,
        platform,
    );
    let j = JobCtx { t, job_id, job_key };
    let jr = JobRef {
        id: job_id,
        key: j.job_key.clone(),
    };
    let by = Actor::member(&sub, platform);

    // Preparing: the pack refresh the old handler ran before its transaction.
    crate::knowledge::packs::resolve::prepare_cut(st, tenant, &jr, input.adopt_pins.as_deref())
        .await?;

    // Phase compiling, guarded on our lease (zero rows = the lease moved on: stop, never compile for nobody).
    {
        let mut tx = tenancy::begin_scoped(&st.db, tenant).await?;
        let moved = sqlx::query(
            "UPDATE release_cut SET phase = 'compiling', updated_at = now() \
             WHERE id = $1 AND state = 'running' AND lease_owner = $2",
        )
        .bind(id)
        .bind(owner)
        .execute(&mut *tx)
        .await?
        .rows_affected();
        if moved == 0 {
            tx.rollback().await?;
            return Ok(());
        }
        crate::audit::record(
            &mut tx,
            &by,
            Event::new("release.cut_started", "release", id.to_string()).job(&j.job_key),
        )
        .await?;
        tx.commit().await?;
    }

    // CONC-1: resolve slot-sync block reasons (DNS) before the transaction opens.
    let slot_blocks = crate::services::load_slot_blocks(&st.db, j.t.tenant).await?;
    // Compiling + finalizing in ONE transaction: the release and the cut's `succeeded` commit together, and the
    // row lock makes a reclaiming claim UPDATE wait until this commits (or rolls back).
    let mut tx = j.begin(&st.db).await?;
    design::ensure_job(&mut tx, &st.design, &jr).await?;
    let lock: Option<(String, Option<String>)> =
        sqlx::query_as("SELECT state, lease_owner FROM release_cut WHERE id = $1 FOR UPDATE")
            .bind(id)
            .fetch_optional(&mut *tx)
            .await?;
    match lock {
        Some((state, holder)) if state == "running" && holder.as_deref() == Some(owner) => {}
        _ => {
            tx.rollback().await?;
            return Ok(());
        }
    }
    let cut = approve::approve(&mut tx, st, &j, &input, &slot_blocks).await?;
    let release = summary::row(&mut tx, &jr, &cut.release_id).await?;
    let result = json!({
        "release": release,
        "created": cut.created,
        "applied": cut.applied,
        // Which cache served the compile (compiled | l1 | l2): the proof's deterministic cache evidence.
        "cache": st.compiler.last_compile_source(),
    });
    let finalized = sqlx::query(
        "UPDATE release_cut SET state = 'succeeded', phase = NULL, cache_source = $5, release_id = $2, \
                result = $3, error = NULL, lease_owner = NULL, leased_until = NULL, updated_at = now() \
         WHERE id = $1 AND state = 'running' AND lease_owner = $4",
    )
    .bind(id)
    .bind(&cut.release_id)
    .bind(&result)
    .bind(owner)
    .bind(st.compiler.last_compile_source())
    .execute(&mut *tx)
    .await?
    .rows_affected();
    if finalized != 1 {
        // The lease moved on mid-compile: undo the release rather than leave an unrecorded cut.
        tx.rollback().await?;
        return Ok(());
    }
    tx.commit().await?;
    if cut.created {
        // After the COMMIT: a hook sees the committed release and cannot undo or block the cut.
        st.release_approved.spawn_after_commit(
            st.db.clone(),
            crate::release::hooks::Approved {
                tenant,
                job: jr,
                release_id: cut.release_id.clone(),
                by: j.t.actor(),
            },
        );
    }
    Ok(())
}

/// Store the failure on the cut (guarded on our lease) and audit it as the requester.
async fn fail(st: &AppState, tenant: Uuid, id: Uuid, owner: &str, e: &ApiError) {
    tracing::warn!(cut = %id, code = e.code(), error = %e, "release_cut_failed");
    let error = error_json(e);
    let marked = async {
        let mut tx = tenancy::begin_scoped(&st.db, tenant).await?;
        let updated = sqlx::query(
            "UPDATE release_cut SET state = 'failed', phase = NULL, error = $2, \
                    cache_source = CASE WHEN phase IN ('compiling', 'applying') THEN $4 ELSE NULL END, \
                    lease_owner = NULL, leased_until = NULL, updated_at = now() \
             WHERE id = $1 AND state = 'running' AND lease_owner = $3",
        )
        .bind(id)
        .bind(&error)
        .bind(owner)
        .bind(st.compiler.last_compile_source())
        .execute(&mut *tx)
        .await?
        .rows_affected();
        if updated == 1 {
            let requested: Option<Value> =
                sqlx::query_scalar("SELECT requested_by FROM release_cut WHERE id = $1")
                    .bind(id)
                    .fetch_optional(&mut *tx)
                    .await?;
            let sub = requested
                .as_ref()
                .and_then(|v| v.get("sub"))
                .and_then(Value::as_str)
                .unwrap_or("release-cut");
            let platform = requested
                .as_ref()
                .and_then(|v| v.get("platform"))
                .and_then(Value::as_bool)
                .unwrap_or(false);
            crate::audit::record(
                &mut tx,
                &Actor::member(sub, platform),
                Event::new("release.cut_failed", "release", id.to_string())
                    .failed(e.code())
                    .detail("message", e.to_string()),
            )
            .await?;
        }
        tx.commit().await?;
        Ok::<(), ApiError>(())
    }
    .await;
    if let Err(e) = marked {
        tracing::warn!(cut = %id, error = %e, "release_cut_fail_not_recorded");
    }
}

/// The API error as the JSON the console shows: `{code, message, status, ...extra}` (the extra carries
/// `blocking` / `violations` / `errors` for the refusals that have them).
fn error_json(e: &ApiError) -> Value {
    let (status, code) = e.status_and_code();
    let mut obj = Map::new();
    if let ApiError::Detailed { extra, .. } = e {
        for (k, v) in extra {
            obj.insert(k.clone(), v.clone());
        }
    }
    obj.insert("code".to_string(), json!(code));
    obj.insert(
        "message".to_string(),
        json!(match e {
            ApiError::Internal(_) => "Something went wrong on our side.".to_string(),
            other => other.to_string(),
        }),
    );
    obj.insert("status".to_string(), json!(status.as_u16()));
    Value::Object(obj)
}

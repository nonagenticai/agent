//! The sweep of attachments nobody will read again (SW-9 lifecycle, 0223 `agent_conversation_attachment_sweep`): an
//! upload still unlinked after one hour and a soft-deleted row older than one hour. A linked attachment stays with its
//! conversation. Every tenant, through the definer function; same shape as the web chat counter sweep.
//!
//! **Linked attachments have no age-based retention sweep here (deliberate).** A linked row (`message_id` set) is part
//! of the conversation transcript: its lifecycle is the conversation's (`conversation_attachment_conversation` FK,
//! `ON DELETE CASCADE`), the message FK is `ON DELETE SET NULL` so deleting a linked row would silently strip a
//! message's attachment, and 0223's contract says a linked attachment goes only with its conversation. No retention
//! period, legal-hold or archive contract exists in this schema, so a time-based delete of linked chat attachments
//! would mutate historical/possibly-resumed conversations and is not added here; an age-bounded retention policy
//! needs an explicit owner/product decision and a migration (and must consider active conversations and exports)
//! before it can be built. Unlinked and soft-deleted rows keep the 1 h sweep and tombstone worker above.
//!
//! Then the tombstone worker: every deleted attachment row (this sweep, a conversation cascade, a staff
//! delete) left a `conversation_attachment_tombstone` through the 0223 trigger. Each tick deletes the due tombstones'
//! artifacts at artifact_service with the tenant's credentials in order — the minted `App::Agent` bearer first (the
//! runner uploads generated attachments with it, and `X-Visibility: user` rows are visible only to that licence
//! subject), then the tenant's standalone stored licence for rows uploaded through it. A 404 from one credential does
//! not prove the artifact is gone; the delete succeeds when the service answers 2xx or every credential answers 404.
//! Credential acquisition is fail-closed: ANY mint failure (including `MintError::Refused`: 4xx codes such as 408/429
//! or `no_app_licence`/`app_not_in_bundle` do not prove the tenant never held a bundle bearer), an unreadable stored
//! licence, or a stored licence that was cleared while a replacement is being issued (a re-issue / re-mint window:
//! the tenant previously held one, so a stored-licence-owned artifact may still exist) leaves the credential set
//! incomplete and keeps the tombstone/intent pending (unless a 2xx delete proves removal), because a 404 or empty
//! answer from the remaining credentials is not proof. A stored licence cleared (or a stale stored token left by
//! offboard) for a tenant that can never be minted again (`StoredLicence::ClearedPermanent`: archived, the terminal
//! tenant status, or the platform-owned tenant that holds none by design) is a definitive absence: the stale token
//! is never presented, the remaining minted-bearer credential is the complete view, and an absence-only answer
//! settles the row instead of retrying forever. The tombstone is dropped on success and kept with
//! `attempts` + `last_error_at` on failure (back-off 30 s *
//! 2^attempts, at most 1 h; the due list and the updates are definer functions, the credentials come from the tenant's
//! own scoped transaction). Metrics: `agent_attachment_tombstones_total{outcome=deleted|failed}` and the gauge
//! `agent_attachment_tombstones_pending`.
use std::time::Duration;

use sqlx::PgPool;
use uuid::Uuid;

use super::artifacts::{ArtifactsClient, DeleteOutcome, Licence, StoredLicence};
use crate::state::AppState;
use crate::tenants::app_licence::App;

/// How often the sweep runs.
pub const SWEEP_EVERY: Duration = Duration::from_secs(600);
/// The most tombstones one tick works.
pub const TOMBSTONE_BATCH: i32 = 50;
/// How often the tombstone worker runs. Short: a deleted conversation's files should not linger.
pub const TOMBSTONE_EVERY: Duration = Duration::from_secs(60);

/// Delete the swept rows: how many.
pub async fn sweep(db: &PgPool) -> Result<i32, sqlx::Error> {
    sqlx::query_scalar("SELECT agent_conversation_attachment_sweep()")
        .fetch_one(db)
        .await
}

/// What one tombstone pass did.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Tombstones {
    pub deleted: u32,
    pub failed: u32,
}

/// Work the due tombstones: delete each artifact at artifact_service and settle its tombstone.
pub async fn process_tombstones(st: &AppState) -> Result<Tombstones, sqlx::Error> {
    let due: Vec<(Uuid, Uuid)> =
        sqlx::query_as("SELECT tenant_id, artifact_id FROM agent_attachment_tombstones_due($1)")
            .bind(TOMBSTONE_BATCH)
            .fetch_all(&st.db)
            .await?;
    let client = ArtifactsClient::for_state(st);
    let mut out = Tombstones::default();
    for (tenant, artifact) in due {
        let creds = sweep_credentials(st, &client, tenant).await;
        if creds.licences.is_empty() {
            tracing::warn!(%tenant, "attachment_delete_without_licence");
        }
        if delete_artifact(&client, &creds, artifact).await {
            sqlx::query("SELECT agent_attachment_tombstone_done($1, $2)")
                .bind(tenant)
                .bind(artifact)
                .execute(&st.db)
                .await?;
            out.deleted += 1;
            metrics::counter!("agent_attachment_tombstones_total", "outcome" => "deleted")
                .increment(1);
        } else {
            sqlx::query("SELECT agent_attachment_tombstone_failed($1, $2)")
                .bind(tenant)
                .bind(artifact)
                .execute(&st.db)
                .await?;
            out.failed += 1;
            metrics::counter!("agent_attachment_tombstones_total", "outcome" => "failed")
                .increment(1);
        }
    }
    let pending: i64 = sqlx::query_scalar("SELECT agent_attachment_tombstones_pending()")
        .fetch_one(&st.db)
        .await?;
    metrics::gauge!("agent_attachment_tombstones_pending").set(pending as f64);
    Ok(out)
}

/// What one upload-intent pass did.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Intents {
    /// Intents settled: their artifacts (if any) deleted, or closed meanwhile by the upload itself.
    pub resolved: u32,
    pub failed: u32,
}

/// Resolve the upload intents older than 15 minutes (0223): an upload whose process died before its row was inserted.
/// Each is claimed (so a late upload cannot keep a row naming the bytes), its artifacts are found by the tag
/// `att:<attachment id>` at artifact_service and deleted (none found = done), and the intent is dropped. A failure
/// keeps the intent with `attempts` + `last_error_at` (same back-off as the tombstones).
pub async fn process_intents(st: &AppState) -> Result<Intents, sqlx::Error> {
    let due: Vec<(Uuid, Uuid)> =
        sqlx::query_as("SELECT tenant_id, attachment_id FROM agent_attachment_intents_due($1)")
            .bind(TOMBSTONE_BATCH)
            .fetch_all(&st.db)
            .await?;
    let client = ArtifactsClient::for_state(st);
    let mut out = Intents::default();
    for (tenant, att) in due {
        let claimed: bool = sqlx::query_scalar("SELECT agent_attachment_intent_claim($1, $2)")
            .bind(tenant)
            .bind(att)
            .fetch_one(&st.db)
            .await?;
        if !claimed {
            // the upload finished and closed its intent between the list and the claim
            continue;
        }
        if resolve_intent(st, &client, tenant, att).await {
            sqlx::query("SELECT agent_attachment_intent_done($1, $2)")
                .bind(tenant)
                .bind(att)
                .execute(&st.db)
                .await?;
            out.resolved += 1;
            metrics::counter!("agent_attachment_intents_total", "outcome" => "resolved")
                .increment(1);
        } else {
            sqlx::query("SELECT agent_attachment_intent_failed($1, $2)")
                .bind(tenant)
                .bind(att)
                .execute(&st.db)
                .await?;
            out.failed += 1;
            metrics::counter!("agent_attachment_intents_total", "outcome" => "failed").increment(1);
        }
    }
    let pending: i64 = sqlx::query_scalar("SELECT agent_attachment_intents_pending()")
        .fetch_one(&st.db)
        .await?;
    metrics::gauge!("agent_attachment_intents_pending").set(pending as f64);
    Ok(out)
}

/// The tenant credentials one sweep operation may present, in order: the minted `App::Agent` bearer (the runner's
/// upload credential, whose licence subject owns `X-Visibility: user` rows), then the standalone stored licence (rows
/// uploaded through the store's `put`).
struct SweepCredentials {
    licences: Vec<Licence>,
    /// False when a credential that could own an artifact could not be obtained: ANY mint failure (`Refused` included
    /// — its 4xx codes include retryable 408/429 and bundle states that do not prove the tenant never held a bundle
    /// bearer), a stored-licence read/decrypt failure, or a stored licence cleared in a re-issue/re-mint window
    /// (`StoredLicence::Cleared`: the licence subject is stable across a re-issue, so its rows may still exist until
    /// the replacement is stored). An absence answer from the obtained credentials cannot prove an artifact gone;
    /// only a 2xx delete does. A definitive absence (the tenant never held a stored licence, or
    /// `StoredLicence::ClearedPermanent`: the tenant is archived or platform-owned and can never mint one) leaves
    /// this true so the remaining credential is a complete view.
    complete: bool,
}

/// Obtain the tenant's sweep credentials. No token is ever logged.
async fn sweep_credentials(
    st: &AppState,
    client: &ArtifactsClient,
    tenant: Uuid,
) -> SweepCredentials {
    let mut licences = Vec::new();
    let mut complete = true;
    match st.bundle_minter.mint(tenant, App::Agent).await {
        Ok(minted) => {
            licences.push(Licence::from_token(
                tenant,
                minted.token.expose().to_owned(),
            ));
        }
        Err(error) => {
            // No mint failure proves the tenant never held a bundle bearer: 4xx Refused includes retryable 408/429
            // and bundle/provisioning states. Keep the set incomplete so only a 2xx delete can settle.
            complete = false;
            tracing::warn!(%tenant, error = ?error, "attachment_sweep_bearer_unavailable");
        }
    }
    match client.stored_licence_of(tenant).await {
        Ok(StoredLicence::Present(lic)) => licences.push(lic),
        Ok(StoredLicence::Absent) => {}
        Ok(StoredLicence::Cleared) => {
            complete = false;
            tracing::warn!(%tenant, "attachment_sweep_stored_licence_in_transition");
        }
        Ok(StoredLicence::ClearedPermanent) => {
            // The tenant can never mint a stored licence again (archived or platform-owned), so no stored-licence
            // credential can own or delete an artifact and any token still stored is stale (never presented): the
            // obtained bearer is the complete view. A non-2xx or unavailable bearer still keeps the tombstone/intent
            // pending.
            tracing::warn!(%tenant, "attachment_sweep_stored_licence_permanently_cleared");
        }
        Ok(StoredLicence::Unreadable) => {
            complete = false;
            tracing::warn!(%tenant, "attachment_sweep_stored_licence_unreadable");
        }
        Err(e) => {
            complete = false;
            tracing::warn!(%tenant, error = %e, "attachment_sweep_licence_read_failed");
        }
    }
    SweepCredentials { licences, complete }
}

/// Delete `artifact` with the obtained credentials in order. A 2xx proves removal and settles immediately; otherwise
/// the tombstone can settle only when at least one credential was obtained, the credential set was complete, and every
/// obtained credential answered 404 (a 404 from one subject does not prove another subject's row is gone). A non-404
/// failure or a missing credential keeps the deletion pending for retry.
async fn delete_artifact(
    client: &ArtifactsClient,
    creds: &SweepCredentials,
    artifact: Uuid,
) -> bool {
    if creds.licences.is_empty() {
        return false;
    }
    let mut all_not_found = true;
    for lic in &creds.licences {
        match client.delete_outcome(lic, artifact).await {
            Ok(DeleteOutcome::Deleted) => return true,
            Ok(DeleteOutcome::NotFound) => {}
            Err(_) => all_not_found = false,
        }
    }
    all_not_found && creds.complete
}

/// Delete every artifact tagged for attachment `att` of `tenant`, trying each obtained credential and deleting with
/// the one that found it. A 2xx delete proves removal and settles even when another credential could not be obtained;
/// an absence-only answer settles only when the credential set was complete and every lookup/delete succeeded. Any
/// error keeps the intent pending for retry.
async fn resolve_intent(st: &AppState, client: &ArtifactsClient, tenant: Uuid, att: Uuid) -> bool {
    let creds = sweep_credentials(st, client, tenant).await;
    if creds.licences.is_empty() {
        tracing::warn!(%tenant, attachment = %att, "attachment_intent_without_licence");
        return false;
    }
    let mut failed = false;
    let mut removed = false;
    for lic in &creds.licences {
        match client.find_by_attachment(lic, att).await {
            Err(_) => failed = true,
            Ok(found) => {
                for artifact in found {
                    match client.delete_outcome(lic, artifact).await {
                        Ok(DeleteOutcome::Deleted) => removed = true,
                        Ok(DeleteOutcome::NotFound) => {}
                        Err(_) => failed = true,
                    }
                }
            }
        }
    }
    !failed && (creds.complete || removed)
}

/// The sweep, then the tombstones it (and every other deletion) left.
pub async fn tick(st: &AppState) -> Result<(i32, Tombstones), sqlx::Error> {
    let swept = sweep(&st.db).await?;
    let t = process_tombstones(st).await?;
    Ok((swept, t))
}

/// The 10-minute sweep; never stops.
pub fn spawn_sweep(st: AppState) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        let mut t = tokio::time::interval(SWEEP_EVERY);
        t.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        loop {
            t.tick().await;
            match sweep(&st.db).await {
                Ok(n) => tracing::info!(deleted = n, "conversation_attachment_sweep"),
                Err(e) => tracing::warn!(error = %e, "conversation_attachment_sweep_failed"),
            }
        }
    })
}

/// The tombstone worker (every minute); never stops.
pub fn spawn_tombstones(st: AppState) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        let mut t = tokio::time::interval(TOMBSTONE_EVERY);
        t.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        loop {
            t.tick().await;
            match process_tombstones(&st).await {
                Ok(o) if o.deleted + o.failed > 0 => {
                    tracing::info!(
                        deleted = o.deleted,
                        failed = o.failed,
                        "attachment_tombstones"
                    )
                }
                Ok(_) => {}
                Err(e) => tracing::warn!(error = %e, "attachment_tombstones_failed"),
            }
            match process_intents(&st).await {
                Ok(o) if o.resolved + o.failed > 0 => {
                    tracing::info!(
                        resolved = o.resolved,
                        failed = o.failed,
                        "attachment_upload_intents"
                    )
                }
                Ok(_) => {}
                Err(e) => tracing::warn!(error = %e, "attachment_upload_intents_failed"),
            }
        }
    })
}

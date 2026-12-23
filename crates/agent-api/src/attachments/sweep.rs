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
//!
//! Credential acquisition is fail-closed: ANY mint failure (including `MintError::Refused`: 4xx codes such as 408/429
//! or `no_app_licence`/`app_not_in_bundle` do not prove the tenant never held a bundle bearer), an unreadable stored
//! licence, or a stored licence that was cleared while a replacement is being issued (a re-issue / re-mint window:
//! the tenant previously held one, so a stored-licence-owned artifact may still exist) leaves the credential set
//! incomplete and keeps the tombstone/intent pending (unless a 2xx delete proves removal), because a 404 or empty
//! answer from the remaining credentials is not proof.
//!
//! **Archived tenants (the terminal status, 0032 `tenants_guard`).** An archived tenant can never mint or repair its
//! stored licence. A stored token still present on an archived tenant (offboard archives first and parks/revokes
//! after commit, leaving `licence_token_encrypted` populated) is still presented after the minted bearer: while
//! revoke is only parked it may still delete with 2xx, and a 404 proves absence for its subject. When it is
//! permanently refused (401/403), the refusal must repeat for `ARCHIVED_REFUSALS_BEFORE_RETAINED` consecutive
//! archived-refusal settles (`refusal_attempts`, cleared by any non-refusal failure) before the owner credential is
//! treated as permanently gone — artifact_service also answers 401 during a transient licence-introspection outage.
//! An archived tenant whose stored token is unreadable or cleared
//! (`StoredLicence::ClearedPermanent`) has no stored credential that can ever heal (reseal skips archived tenants),
//! so it settles after the bearer attempt in one tick. Once the owner credential is gone, an absence-only answer
//! settles the row **terminally as retained** rather than deleted (unless a 2xx delete proved removal), because the
//! blob may still exist at artifact_service and no credential can ever delete it. The row is dropped like a settled
//! one so it never retries; telemetry records the honest outcome (`outcome=retained` metrics, `retained` result
//! counts, one structured warning per terminal settle with reason `owner_credential_permanently_gone`). Active and
//! suspended tenants keep the fail-closed retry on 401/403 and the re-issue-window protection
//! (`StoredLicence::Cleared`).
//!
//! The tombstone is dropped on success/retained settlement and kept with `attempts` + `last_error_at` on failure
//! (back-off 30 s * 2^attempts, at most 1 h; the due list and the updates are definer functions, the credentials come
//! from the tenant's own scoped transaction). Metrics: `agent_attachment_tombstones_total{outcome=deleted|retained|refused|failed}`,
//! `agent_attachment_intents_total{outcome=resolved|retained|refused|failed}` and the gauges
//! `agent_attachment_tombstones_pending` / `agent_attachment_intents_pending`.
use std::time::Duration;

use sqlx::PgPool;
use uuid::Uuid;

use super::artifacts::{ArtifactsClient, DeleteOutcome, Licence, LookupOutcome, StoredLicence};
use crate::state::AppState;
use crate::tenants::app_licence::App;

/// How often the sweep runs.
pub const SWEEP_EVERY: Duration = Duration::from_secs(600);
/// The most tombstones one tick works.
pub const TOMBSTONE_BATCH: i32 = 50;
/// How often the tombstone worker runs. Short: a deleted conversation's files should not linger.
pub const TOMBSTONE_EVERY: Duration = Duration::from_secs(60);
/// Consecutive 401/403 refusals from an archived tenant's stored credential before the owner credential is treated
/// as permanently gone (terminal retained). artifact_service answers 401 during a transient licence-introspection
/// outage (`_authorization_licence` classifies an introspection failure as inactive; under
/// `AUTH_TENANT_PROOF_MODE=enforce` that is 401 `TENANT_PROOF_REQUIRED`, tested by
/// `test_an_introspection_exception_is_refused_not_500`), so one refusal is not proof of a revoked credential.
/// Tracked separately from `attempts` in `refusal_attempts` (migration 0304): only consecutive archived stored-token
/// refusals increment it; any non-refusal failure resets it to 0. `attempts` still increments on every pending settle
/// (refusal or other failure) and still drives the due backoff (30 s × 2^attempts, capped at 1 h): five consecutive
/// refusals from a fresh row span about 15 minutes (30 s × 2^1…2^4) before the fifth settles retained; after prior
/// non-refusal failures the same five refusals take longer because `attempts` starts higher.
pub const ARCHIVED_REFUSALS_BEFORE_RETAINED: i32 = 5;

/// Delete the swept rows: how many.
pub async fn sweep(db: &PgPool) -> Result<i32, sqlx::Error> {
    sqlx::query_scalar("SELECT agent_conversation_attachment_sweep()")
        .fetch_one(db)
        .await
}

/// What one tombstone pass did.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Tombstones {
    /// 2xx removal, or an absence-only 404 settle whose credential set was a complete owner view.
    pub deleted: u32,
    /// Terminal settles without proof of removal: the archived tenant's stored-licence owner credential is
    /// permanently gone, so the blob may remain at artifact_service and the row was dropped to stop retrying.
    pub retained: u32,
    pub failed: u32,
}

/// Work the due tombstones: delete each artifact at artifact_service and settle its tombstone.
pub async fn process_tombstones(st: &AppState) -> Result<Tombstones, sqlx::Error> {
    let due: Vec<(Uuid, Uuid, i32, i32)> = sqlx::query_as(
        "SELECT tenant_id, artifact_id, attempts, refusal_attempts \
           FROM agent_attachment_tombstones_due($1)",
    )
    .bind(TOMBSTONE_BATCH)
    .fetch_all(&st.db)
    .await?;
    let client = ArtifactsClient::for_state(st);
    let mut out = Tombstones::default();
    for (tenant, artifact, _attempts, refusal_attempts) in due {
        let creds = sweep_credentials(st, &client, tenant).await;
        if creds.licences.is_empty() {
            tracing::debug!(%tenant, "attachment_delete_without_licence");
        }
        match delete_artifact(&client, &creds, artifact, refusal_attempts).await {
            Settle::Deleted => {
                sqlx::query("SELECT agent_attachment_tombstone_done($1, $2)")
                    .bind(tenant)
                    .bind(artifact)
                    .execute(&st.db)
                    .await?;
                out.deleted += 1;
                metrics::counter!("agent_attachment_tombstones_total", "outcome" => "deleted")
                    .increment(1);
            }
            Settle::Retained => {
                sqlx::query("SELECT agent_attachment_tombstone_done($1, $2)")
                    .bind(tenant)
                    .bind(artifact)
                    .execute(&st.db)
                    .await?;
                out.retained += 1;
                metrics::counter!("agent_attachment_tombstones_total", "outcome" => "retained")
                    .increment(1);
                tracing::warn!(
                    %tenant,
                    artifact = %artifact,
                    reason = "owner_credential_permanently_gone",
                    "attachment_tombstone_retained"
                );
            }
            Settle::RefusedPending => {
                sqlx::query("SELECT agent_attachment_tombstone_refused($1, $2)")
                    .bind(tenant)
                    .bind(artifact)
                    .execute(&st.db)
                    .await?;
                out.failed += 1;
                metrics::counter!("agent_attachment_tombstones_total", "outcome" => "refused")
                    .increment(1);
            }
            Settle::Pending => {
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
    /// Intents resolved: their artifacts (if any) deleted, or closed meanwhile by the upload itself.
    pub resolved: u32,
    /// Terminal settles without proof of removal: the archived tenant's stored-licence owner credential is
    /// permanently gone, so the intent was dropped to stop retrying.
    pub retained: u32,
    pub failed: u32,
}

/// Resolve the upload intents older than 15 minutes (0223): an upload whose process died before its row was inserted.
/// Each is claimed (so a late upload cannot keep a row naming the bytes), its artifacts are found by the tag
/// `att:<attachment id>` at artifact_service and deleted (none found = done), and the intent is dropped. A failure
/// keeps the intent with `attempts` + `last_error_at` (same back-off as the tombstones).
pub async fn process_intents(st: &AppState) -> Result<Intents, sqlx::Error> {
    let due: Vec<(Uuid, Uuid, i32, i32)> = sqlx::query_as(
        "SELECT tenant_id, attachment_id, attempts, refusal_attempts \
           FROM agent_attachment_intents_due($1)",
    )
    .bind(TOMBSTONE_BATCH)
    .fetch_all(&st.db)
    .await?;
    let client = ArtifactsClient::for_state(st);
    let mut out = Intents::default();
    for (tenant, att, _attempts, refusal_attempts) in due {
        let claimed: bool = sqlx::query_scalar("SELECT agent_attachment_intent_claim($1, $2)")
            .bind(tenant)
            .bind(att)
            .fetch_one(&st.db)
            .await?;
        if !claimed {
            // the upload finished and closed its intent between the list and the claim
            continue;
        }
        match resolve_intent(st, &client, tenant, att, refusal_attempts).await {
            Settle::Deleted => {
                sqlx::query("SELECT agent_attachment_intent_done($1, $2)")
                    .bind(tenant)
                    .bind(att)
                    .execute(&st.db)
                    .await?;
                out.resolved += 1;
                metrics::counter!("agent_attachment_intents_total", "outcome" => "resolved")
                    .increment(1);
            }
            Settle::Retained => {
                sqlx::query("SELECT agent_attachment_intent_done($1, $2)")
                    .bind(tenant)
                    .bind(att)
                    .execute(&st.db)
                    .await?;
                out.retained += 1;
                metrics::counter!("agent_attachment_intents_total", "outcome" => "retained")
                    .increment(1);
                tracing::warn!(
                    %tenant,
                    attachment = %att,
                    reason = "owner_credential_permanently_gone",
                    "attachment_intent_retained"
                );
            }
            Settle::RefusedPending => {
                sqlx::query("SELECT agent_attachment_intent_refused($1, $2)")
                    .bind(tenant)
                    .bind(att)
                    .execute(&st.db)
                    .await?;
                out.failed += 1;
                metrics::counter!("agent_attachment_intents_total", "outcome" => "refused")
                    .increment(1);
            }
            Settle::Pending => {
                sqlx::query("SELECT agent_attachment_intent_failed($1, $2)")
                    .bind(tenant)
                    .bind(att)
                    .execute(&st.db)
                    .await?;
                out.failed += 1;
                metrics::counter!("agent_attachment_intents_total", "outcome" => "failed")
                    .increment(1);
            }
        }
    }
    let pending: i64 = sqlx::query_scalar("SELECT agent_attachment_intents_pending()")
        .fetch_one(&st.db)
        .await?;
    metrics::gauge!("agent_attachment_intents_pending").set(pending as f64);
    Ok(out)
}

/// Which credential a sweep call presents.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum CredentialKind {
    /// The minted `App::Agent` bearer (the runner's own upload credential).
    Bearer,
    /// The tenant's standalone stored licence (rows uploaded through the store's `put`).
    Stored,
}

/// One credential the sweep may present, in order.
struct SweepCredential {
    kind: CredentialKind,
    licence: Licence,
}

/// The tenant credentials one sweep operation may present, in order: the minted `App::Agent` bearer, then the
/// standalone stored licence.
struct SweepCredentials {
    licences: Vec<SweepCredential>,
    /// False when a credential that could own an artifact could not be obtained: ANY mint failure (`Refused` included
    /// — its 4xx codes include retryable 408/429 and bundle states that do not prove the tenant never held a bundle
    /// bearer), a stored-licence read/decrypt failure, or a stored licence cleared in a re-issue/re-mint window
    /// (`StoredLicence::Cleared`: the licence subject is stable across a re-issue, so its rows may still exist until
    /// the replacement is stored). An absence answer from the obtained credentials cannot prove an artifact gone;
    /// only a 2xx delete does. A definitive absence (the tenant never held a stored licence, or an archived tenant's
    /// `StoredLicence::ClearedPermanent`) leaves this true so the remaining credential is a complete view.
    complete: bool,
    /// The tenant is archived (the terminal status): a 401/403 from its stored credential is permanent, and an
    /// absence-only settle is terminal-retained rather than deleted.
    archived: bool,
    /// The stored-licence owner credential is already permanently gone (`ClearedPermanent`).
    owner_gone: bool,
}

/// Which settlement an artifact delete or intent resolve reached.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Settle {
    /// 2xx removal, or a complete absence-only answer with a usable (or never-held) owner credential.
    Deleted,
    /// Terminal settle without proof of removal: the archived tenant's stored-licence owner credential is
    /// permanently gone, so the blob may remain and no credential can ever delete it.
    Retained,
    /// The archived stored credential was refused and the settle stays pending: increment the consecutive refusal
    /// counter (never a lifetime `attempts` check).
    RefusedPending,
    /// Retry later with the same back-off; a non-refusal failure resets the consecutive refusal counter.
    Pending,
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
            licences.push(SweepCredential {
                kind: CredentialKind::Bearer,
                licence: Licence::from_token(tenant, minted.token.expose().to_owned()),
            });
        }
        Err(error) => {
            // No mint failure proves the tenant never held a bundle bearer: 4xx Refused includes retryable 408/429
            // and bundle/provisioning states. Keep the set incomplete so only a 2xx delete can settle.
            complete = false;
            tracing::debug!(%tenant, error = ?error, "attachment_sweep_bearer_unavailable");
        }
    }
    let (stored, archived) = match client.stored_licence_state(tenant).await {
        Ok(pair) => pair,
        Err(e) => {
            complete = false;
            tracing::warn!(%tenant, error = %e, "attachment_sweep_licence_read_failed");
            (StoredLicence::Absent, false)
        }
    };
    let mut owner_gone = false;
    match stored {
        StoredLicence::Present(lic) => licences.push(SweepCredential {
            kind: CredentialKind::Stored,
            licence: lic,
        }),
        StoredLicence::Absent => {}
        StoredLicence::Cleared => {
            complete = false;
            tracing::debug!(%tenant, "attachment_sweep_stored_licence_in_transition");
        }
        StoredLicence::ClearedPermanent => {
            // The archived tenant has no stored token left and can never mint one: no stored-licence credential can
            // ever exist, so the obtained bearer is the complete view. Settlement logs once when it terminates.
            owner_gone = true;
        }
        StoredLicence::Unreadable => {
            complete = false;
            tracing::debug!(%tenant, "attachment_sweep_stored_licence_unreadable");
        }
    }
    SweepCredentials {
        licences,
        complete,
        archived,
        owner_gone,
    }
}

/// Delete `artifact` with the obtained credentials in order. A 2xx proves removal and settles immediately; otherwise
/// the tombstone can settle only when the credential set was complete and every obtained credential answered 404 (a
/// 404 from one subject does not prove another subject's row is gone). On an archived tenant a 401/403 from the
/// stored credential is permanent: the owner credential is gone, so a 404-only answer settles terminal-retained. Any
/// other failure or a missing credential keeps the deletion pending for retry.
async fn delete_artifact(
    client: &ArtifactsClient,
    creds: &SweepCredentials,
    artifact: Uuid,
    refusal_attempts: i32,
) -> Settle {
    if creds.licences.is_empty() {
        return Settle::Pending;
    }
    let mut failed = false;
    let mut archived_refused = false;
    for cred in &creds.licences {
        match client.delete_outcome(&cred.licence, artifact).await {
            Ok(DeleteOutcome::Deleted) => return Settle::Deleted,
            Ok(DeleteOutcome::NotFound) => {}
            Ok(DeleteOutcome::Refused) if cred.kind == CredentialKind::Stored && creds.archived => {
                archived_refused = true;
            }
            Ok(DeleteOutcome::Refused) | Err(_) => failed = true,
        }
    }
    if failed || !creds.complete {
        return Settle::Pending;
    }
    if archived_refused {
        if refusal_attempts.saturating_add(1) >= ARCHIVED_REFUSALS_BEFORE_RETAINED {
            Settle::Retained
        } else {
            Settle::RefusedPending
        }
    } else if creds.owner_gone {
        Settle::Retained
    } else {
        Settle::Deleted
    }
}

/// Delete every artifact tagged for attachment `att` of `tenant`, trying each obtained credential and deleting with
/// the one that found it. Settlement is fail-closed: every reachable lookup must succeed and every found artifact's
/// delete must answer 2xx/404 before the intent can settle. A partial failure keeps it pending even when another
/// delete answered 2xx. On an archived tenant a 401/403 from the stored credential means its owner credential is
/// permanently gone: the bearer lookups/deletes must still all succeed, and the intent settles `Deleted` only when an
/// artifact was actually removed (2xx) — an absence-only answer runs the consecutive-refusal limit and settles
/// terminal-retained. Any other error keeps the intent pending for retry.
async fn resolve_intent(
    st: &AppState,
    client: &ArtifactsClient,
    tenant: Uuid,
    att: Uuid,
    refusal_attempts: i32,
) -> Settle {
    let creds = sweep_credentials(st, client, tenant).await;
    if creds.licences.is_empty() {
        tracing::debug!(%tenant, attachment = %att, "attachment_intent_without_licence");
        return Settle::Pending;
    }
    let mut failed = false;
    let mut removed = false;
    let mut archived_refused = false;
    for cred in &creds.licences {
        let stored_refused = cred.kind == CredentialKind::Stored && creds.archived;
        match client.find_by_attachment_outcome(&cred.licence, att).await {
            Err(_) => failed = true,
            Ok(LookupOutcome::Refused) if stored_refused => archived_refused = true,
            Ok(LookupOutcome::Refused) => failed = true,
            Ok(LookupOutcome::Found(found)) => {
                for artifact in found {
                    match client.delete_outcome(&cred.licence, artifact).await {
                        Ok(DeleteOutcome::Deleted) => removed = true,
                        Ok(DeleteOutcome::NotFound) => {}
                        Ok(DeleteOutcome::Refused) if stored_refused => archived_refused = true,
                        Ok(DeleteOutcome::Refused) | Err(_) => failed = true,
                    }
                }
            }
        }
    }
    // A partial failure never drops the intent while any artifact could remain: every reachable lookup must have
    // succeeded and every found artifact delete must have succeeded (2xx/404). A confirmed 2xx delete proves removal
    // even when a credential could not be obtained (e.g. a legacy tenant with no bundle mint, stored-licence only);
    // an incomplete credential set only blocks an absence-only settle.
    if failed {
        return Settle::Pending;
    }
    if removed {
        return Settle::Deleted;
    }
    if !creds.complete {
        return Settle::Pending;
    }
    if archived_refused {
        if refusal_attempts.saturating_add(1) >= ARCHIVED_REFUSALS_BEFORE_RETAINED {
            Settle::Retained
        } else {
            Settle::RefusedPending
        }
    } else if creds.owner_gone {
        Settle::Retained
    } else {
        Settle::Deleted
    }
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
                Ok(o) if o.deleted + o.retained + o.failed > 0 => {
                    tracing::info!(
                        deleted = o.deleted,
                        retained = o.retained,
                        failed = o.failed,
                        "attachment_tombstones"
                    )
                }
                Ok(_) => {}
                Err(e) => tracing::warn!(error = %e, "attachment_tombstones_failed"),
            }
            match process_intents(&st).await {
                Ok(o) if o.resolved + o.retained + o.failed > 0 => {
                    tracing::info!(
                        resolved = o.resolved,
                        retained = o.retained,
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

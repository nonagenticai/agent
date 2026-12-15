//! Members (B1 T8, T12): sessions ([`seen`]) — licences exist per tenant only (`tenants.licence_id`), so the member
//! lifecycle (invite, accept, disable, enable, rehome) makes no licences call; the tenant licence is minted and
//! revoked by crate::tenants::lifecycle. The admin routes are crate::routes::users; invite list / resend / revoke /
//! expiry are [`invites`] (B1b, crate::routes::invites).
pub mod accept;
pub mod invites;
pub mod names;
pub mod seen;

use uuid::Uuid;

use crate::audit::{self, Actor, Event};
use crate::error::ApiResult;
use crate::identity::RevokeOutcome;
use crate::state::AppState;
use crate::tenancy::begin_scoped;

/// What a licence mint did (crate::tenants::lifecycle::ensure_tenant_licence).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum MintOutcome {
    /// Nothing to mint (the tenant already has a licence, or is not active).
    NotPending,
    /// Minted and stored; the licence id.
    Stored(String),
    /// Another runner stored first; this run's licence was revoked (unless it was the same licence).
    LostRace,
    /// Licences refused or was unreachable: the tenant stays without an id with this error code; the tick retries.
    Failed(&'static str),
}

/// The `licence_revocation.actor` of a lost race's give-back (no person asked for it).
pub const LOST_RACE_ACTOR: &str = "agent-api";

/// A losing minter's licence whose revoke did not take (CP `license_provision_orphan_unrevoked_total` +
/// `sweepTenantLicences`): counted in `agent_license_orphan_unrevoked_total` and parked in
/// `tenants.licence_revoke_pending`, so the licence reconciler (every provisioning tick, D77 L7) retries the revoke
/// with its backoff until it lands. A revoked licence is nothing to do. Never fails the caller.
pub async fn orphan_if_unrevoked(st: &AppState, tenant: Uuid, license_id: &str, r: &RevokeOutcome) {
    if *r == RevokeOutcome::Revoked {
        // B7 T3c: a confirmed give-back is tombstoned (`via = lost_race`), so the id is never stored again.
        let res = async {
            let mut tx = begin_scoped(&st.db, tenant).await?;
            crate::licensing::store::record_revocation(
                &mut tx,
                tenant,
                license_id,
                crate::licensing::store::Via::LostRace,
                LOST_RACE_ACTOR,
                None,
            )
            .await?;
            tx.commit().await?;
            Ok::<_, crate::error::ApiError>(())
        }
        .await;
        if let Err(e) = res {
            tracing::warn!(%tenant, error = %e, "licence_lost_race_tombstone_failed");
        }
        return;
    }
    metrics::counter!("agent_license_orphan_unrevoked_total").increment(1);
    tracing::warn!(%tenant, outcome = ?r, "licence_loser_not_revoked_parked");
    let res = async {
        let mut tx = begin_scoped(&st.db, tenant).await?;
        park(&mut tx, tenant, license_id).await?;
        tx.commit().await?;
        Ok::<_, crate::error::ApiError>(())
    }
    .await;
    if let Err(e) = res {
        tracing::error!(
            %tenant,
            error = %e,
            remediation = "an unrevoked licence could not be parked; revoke it in licences by hand",
            "licence_orphan_park_failed"
        );
    }
}

/// What [`crate::tenants::lifecycle::revoke_tenant_licence`] / `drain_parked` did.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RevokeResult {
    /// Nothing to revoke for that id (not parked, or held by the live tenant).
    NothingToRevoke,
    /// Licences revoked it; the id is unparked and tombstoned.
    Revoked(String),
    /// Licences did not revoke it (a no-op 200, a refusal, an outage): the id stays parked for the tick; the code
    /// (audited `license.revoke_failed`) and the licence id.
    Failed(&'static str, String),
}

/// The audit code of a revoke that did not happen.
pub fn revoke_code(r: &RevokeOutcome) -> &'static str {
    match r {
        RevokeOutcome::Revoked => "revoked",
        RevokeOutcome::NotRevoked(code) => code,
        RevokeOutcome::Unavailable(_) => "licences_unavailable",
    }
}

/// The outcome of one access email (execute-actions-email, crate::identity::Identity::send_access) — B1b T11: an
/// `info` line on success (`warn` on failure) with the tenant, the subject and the action (`via`: `invite`,
/// `invite_resend`, `first_admin`, `signup`), and one tenant audit row `user.invite_email`, success or failure (the
/// code). Never an email address or a token. A failed audit write is logged, never fails the caller (the email's
/// fate is already decided).
pub async fn access_email_outcome(
    st: &AppState,
    tenant: Uuid,
    actor: &Actor,
    sub: &str,
    via: &'static str,
    r: &Result<crate::identity::Access, crate::identity::AccessError>,
) {
    let e = match r {
        Ok(access) => {
            tracing::info!(%tenant, sub, action = via, access = access.as_str(), "access_email_sent");
            Event::new("user.invite_email", "user", sub)
                .detail("via", via)
                .detail("access", access.as_str())
        }
        Err(err) => {
            tracing::warn!(%tenant, sub, action = via, code = err.code, error = %err.error, "access_email_failed");
            Event::new("user.invite_email", "user", sub)
                .failed(err.code)
                .detail("via", via)
        }
    };
    if let Err(err) = audit::record_alone(&st.db, tenant, actor, e).await {
        tracing::warn!(%tenant, error = %err, "access_email_audit_failed");
    }
}

/// Park `license_id` in `tenants.licence_revoke_pending` (once): the provisioning tick revokes it (D77 L6/L7).
pub async fn park(conn: &mut sqlx::PgConnection, tenant: Uuid, license_id: &str) -> ApiResult<()> {
    sqlx::query(
        "UPDATE tenants SET licence_revoke_pending = array_append(licence_revoke_pending, $2) \
          WHERE id = $1 AND NOT ($2 = ANY (licence_revoke_pending))",
    )
    .bind(tenant)
    .bind(license_id)
    .execute(conn)
    .await?;
    Ok(())
}

/// Drop `license_id` from `tenants.licence_revoke_pending` (it was revoked).
pub async fn unpark(
    conn: &mut sqlx::PgConnection,
    tenant: Uuid,
    license_id: &str,
) -> ApiResult<()> {
    sqlx::query(
        "UPDATE tenants SET licence_revoke_pending = array_remove(licence_revoke_pending, $2) \
          WHERE id = $1 AND $2 = ANY (licence_revoke_pending)",
    )
    .bind(tenant)
    .bind(license_id)
    .execute(conn)
    .await?;
    Ok(())
}

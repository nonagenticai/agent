-- 0313 — signups are BYO only: no inference-router licence is provisioned (owner ruling 2026-12-30). Forward-only.
--
-- A tenant registers its own model endpoints; the platform's GPU gateway is not part of a signup. The provisioned apps
-- are therefore strata-rag and strata-ingest (crate::tenants::app_licence::ALL):
--   - `refused_at`: when licences last refused to cover the app, so the tenant does not have it. That is an answer, not a
--     failure to retry (`last_error` says `not_granted: <reason>`), and it holds for one day: a plan added later must
--     still give the tenant its licence.
--   - the backfill picks only tenants with one of those two apps neither provisioned nor refused in the last day.
--     Before, it counted three apps while inference-router was never provisioned, so every tenant stayed on the work
--     list forever. A tenant with an app licences never answered for goes before one that is only asked again.
-- Existing `inference-router` rows are left as they are, and so is the CHECK on `app_key`: a tenant that already holds
-- that licence keeps it. Nothing here grants or revokes a licence.
ALTER TABLE tenant_app_licence ADD COLUMN refused_at timestamptz;
ALTER TABLE tenant_app_licence ADD CONSTRAINT tenant_app_licence_refused_or_provisioned
    CHECK (refused_at IS NULL OR provisioned_at IS NULL);

CREATE OR REPLACE FUNCTION agent_app_licence_work(p_limit bigint) RETURNS TABLE (tenant_id uuid)
    LANGUAGE sql STABLE SECURITY DEFINER
    SET search_path = public, pg_temp
    AS $$
        SELECT t.id
          FROM tenants t
          LEFT JOIN licence_work_backoff b
                 ON b.kind = 'app_licence' AND b.tenant_id = t.id AND b.item = ''
         WHERE t.status = 'active' AND t.licence_id IS NOT NULL AND NOT t.platform_owned
           AND (SELECT count(*) FROM tenant_app_licence a
                 WHERE a.tenant_id = t.id AND a.app_key IN ('strata-rag', 'strata-ingest')
                   AND (a.provisioned_at IS NOT NULL OR a.refused_at > now() - interval '1 day')) < 2
           AND (b.next_attempt_at IS NULL OR b.next_attempt_at <= now())
         ORDER BY (SELECT count(*) FROM tenant_app_licence a
                    WHERE a.tenant_id = t.id AND a.app_key IN ('strata-rag', 'strata-ingest')
                      AND (a.provisioned_at IS NOT NULL OR a.refused_at IS NOT NULL)) >= 2,
                  b.next_attempt_at NULLS FIRST, t.created_at
         LIMIT p_limit
    $$;
REVOKE ALL ON FUNCTION agent_app_licence_work(bigint) FROM PUBLIC;
GRANT EXECUTE ON FUNCTION agent_app_licence_work(bigint) TO agent_platform;

CREATE OR REPLACE FUNCTION agent_licence_backoff_prune() RETURNS bigint
    LANGUAGE sql VOLATILE SECURITY DEFINER
    SET search_path = public, pg_temp
    AS $$
        WITH gone AS (
            DELETE FROM licence_work_backoff b
             WHERE NOT CASE b.kind
                 WHEN 'parked' THEN EXISTS (
                     SELECT 1 FROM tenants t WHERE t.id = b.tenant_id AND b.item = ANY (t.licence_revoke_pending))
                 WHEN 'tenant' THEN EXISTS (
                     SELECT 1 FROM tenants t WHERE t.id = b.tenant_id AND t.status = 'active' AND t.licence_id IS NULL
                        AND NOT t.platform_owned)
                 WHEN 'app_licence' THEN EXISTS (
                     SELECT 1 FROM tenants t WHERE t.id = b.tenant_id AND t.status = 'active' AND NOT t.platform_owned
                        AND (SELECT count(*) FROM tenant_app_licence a
                              WHERE a.tenant_id = t.id AND a.app_key IN ('strata-rag', 'strata-ingest')
                                AND (a.provisioned_at IS NOT NULL OR a.refused_at > now() - interval '1 day')) < 2)
                 ELSE false
             END
            RETURNING 1
        )
        SELECT count(*) FROM gone
    $$;
REVOKE ALL ON FUNCTION agent_licence_backoff_prune() FROM PUBLIC;
GRANT EXECUTE ON FUNCTION agent_licence_backoff_prune() TO agent_platform;

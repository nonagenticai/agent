-- 0267 — the pending-licence gauge excludes the platform-owned tenant (`AgentLicencePending` alert).
--
-- `agent_licence_pending()` (0090 R4) listed every active tenant, so the platform bootstrap tenant
-- (`tenants.platform_owned`, 0050 / D70 — it holds no licence by design) kept a permanent
-- `agent_licence_pending_seconds` series and the fleet alert fired forever. 0226/0227 already skip the
-- platform tenant in the licence WORK lists; this applies the same exclusion to the gauge. Body copied
-- from 0090 with only the WHERE filter changed. Forward-only (pre-prod).
SET LOCAL check_function_bodies = off;

CREATE OR REPLACE FUNCTION agent_licence_pending()
    RETURNS TABLE (tenant_id uuid, pending_seconds double precision)
    LANGUAGE sql STABLE SECURITY DEFINER
    SET search_path = pg_catalog, public, pg_temp
    AS $$
        SELECT t.id,
               GREATEST(0, COALESCE(EXTRACT(EPOCH FROM now() - LEAST(
                   (SELECT LEAST(t.updated_at, b.first_failed_at)
                      FROM (SELECT 1) one
                      LEFT JOIN licence_work_backoff b
                             ON b.kind = 'tenant' AND b.tenant_id = t.id AND b.item = ''
                     WHERE t.licence_id IS NULL),
                   (SELECT min(LEAST(e.updated_at, b.first_failed_at))
                      FROM member_entitlement e
                      LEFT JOIN licence_work_backoff b
                             ON b.kind = 'mint' AND b.tenant_id = e.tenant_id AND b.item = e.user_sub
                     WHERE e.tenant_id = t.id AND e.status = 'pending')
               ))::double precision, 0))
          FROM tenants t
         WHERE t.status = 'active' AND NOT t.platform_owned
         ORDER BY t.id
    $$;
REVOKE ALL ON FUNCTION agent_licence_pending() FROM PUBLIC;
GRANT EXECUTE ON FUNCTION agent_licence_pending() TO agent_platform;

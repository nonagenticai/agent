-- 0295 — the tenant registry's provisioning badge counts provisioning outbox rows only.
--
-- `provision_outbox` carries two unrelated kinds of work: provisioning ops (licences, strata_rag,
-- strata_ingest) and connector webhook deliveries (`op = 'connector_webhook'`, 0263/0264). The rollup
-- counted every failed/dead row, so a tenant whose webhook receiver answered 405 once showed
-- `provisioning: failed` with 215 rows forever (Demo Retail, 2026-12-03) even though its provisioning
-- had succeeded. Provisioning is per target (licences / strata_rag / strata_ingest); webhook delivery
-- retries are the drainer's and must not colour the tenant's provisioning state.
--
-- Same definition as 0269 with `o.op <> 'connector_webhook'` on the counts and the latest-row aggregate.

CREATE OR REPLACE FUNCTION agent_platform_tenant_rollup()
    RETURNS TABLE (
        id uuid, name text, status text, residency text, brand text, description text, industry text,
        created_at timestamptz, suspended_at timestamptz, archived_at timestamptz, licence_id text,
        jobs bigint, users_active bigint, admins bigint, disabled bigint, invited bigint,
        prov_open bigint, prov_failed bigint, prov_dead bigint, provision jsonb
    )
    LANGUAGE sql STABLE SECURITY DEFINER
    SET search_path = public, pg_temp
    AS $$
        SELECT t.id, t.name, t.status, t.residency, t.brand, t.description, t.industry,
               t.created_at, t.suspended_at, t.archived_at, t.licence_id,
               (SELECT count(*) FROM jobs j WHERE j.tenant_id = t.id AND j.status <> 'archived'),
               (SELECT count(*) FROM users u
                 WHERE u.tenant_id = t.id AND u.disabled_at IS NULL AND u.invited_at IS NULL),
               (SELECT count(*) FROM users u
                 WHERE u.tenant_id = t.id AND u.disabled_at IS NULL AND 'tenant_admin' = ANY (u.roles)),
               (SELECT count(*) FROM users u WHERE u.tenant_id = t.id AND u.disabled_at IS NOT NULL),
               (SELECT count(*) FROM users u
                 WHERE u.tenant_id = t.id AND u.disabled_at IS NULL AND u.invited_at IS NOT NULL),
               (SELECT count(*) FROM provision_outbox o
                 WHERE o.tenant_id = t.id AND o.op <> 'connector_webhook'
                   AND o.status IN ('pending', 'in_flight')),
               (SELECT count(*) FROM provision_outbox o
                 WHERE o.tenant_id = t.id AND o.op <> 'connector_webhook' AND o.status = 'failed'),
               (SELECT count(*) FROM provision_outbox o
                 WHERE o.tenant_id = t.id AND o.op <> 'connector_webhook' AND o.status = 'dead'),
               COALESCE((
                   SELECT jsonb_agg(jsonb_build_object('target', l.target, 'status', l.status::text,
                                                       'last_error_code', l.last_error_code) ORDER BY l.target)
                     FROM (SELECT DISTINCT ON (o.target) o.target, o.status, o.last_error_code
                             FROM provision_outbox o
                            WHERE o.tenant_id = t.id AND o.op <> 'connector_webhook'
                            ORDER BY o.target, o.created_at DESC, o.id DESC) l
               ), '[]'::jsonb)
          FROM tenants t
         ORDER BY t.name, t.id
    $$;

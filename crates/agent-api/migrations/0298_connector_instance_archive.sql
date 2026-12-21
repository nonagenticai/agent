-- 0298 — a tenant system (connector_instance) may be archived (owner 2026-12-21). Leftover test systems could
-- not be removed: the row, its credential, sample and history stayed addressable forever. Archiving soft-retires
-- the instance: the row, its contract results and the tenant's call/audit history stay; the credential and sample
-- are wiped, pending authorization-code connect states are consumed, and the system leaves every read, route
-- resolution, runtime scope and cross-tenant pin read. The archive is terminal.
--
-- Modelled on the job archive (0269): `archived_at` + `archived_by` with a pair CHECK, and a BEFORE UPDATE guard
-- trigger that raises `connector_instance_archived` once archived. `agent_tenant_purge()` disables the table's
-- non-internal triggers for a whole-tenant erasure, so erasure still removes archived instances.
-- Forward-only.

ALTER TABLE connector_instance ADD COLUMN IF NOT EXISTS archived_at timestamptz;
ALTER TABLE connector_instance ADD COLUMN IF NOT EXISTS archived_by text;
ALTER TABLE connector_instance
    DROP CONSTRAINT IF EXISTS connector_instance_archived_pair,
    ADD CONSTRAINT connector_instance_archived_pair
        CHECK ((archived_at IS NULL) = (archived_by IS NULL)
               AND (archived_by IS NULL OR btrim(archived_by) <> ''));

CREATE OR REPLACE FUNCTION connector_instance_archived_guard() RETURNS trigger
    LANGUAGE plpgsql
    SET search_path = pg_catalog, public, pg_temp
    AS $$
BEGIN
    IF OLD.archived_at IS NOT NULL THEN
        RAISE EXCEPTION 'connector_instance_archived';
    END IF;
    RETURN NEW;
END $$;
DROP TRIGGER IF EXISTS connector_instance_archived_guard ON connector_instance;
CREATE TRIGGER connector_instance_archived_guard BEFORE UPDATE ON connector_instance
    FOR EACH ROW EXECUTE FUNCTION connector_instance_archived_guard();

-- 0152's definition, with archived instances out of the cross-tenant pin reads (P16 coverage, P17 usage).
CREATE OR REPLACE FUNCTION agent_connector_pins()
    RETURNS TABLE (
        tenant_id uuid, tenant_name text, instance_id text, env text, template_key text, template_version text,
        label text, status text
    )
    LANGUAGE sql STABLE SECURITY DEFINER
    SET search_path = pg_catalog, public, pg_temp
    AS $$
        SELECT t.id, t.name, ci.id, ci.env, ci.template_key, ci.template_version, ci.label, ci.status
          FROM connector_instance ci
          JOIN tenants t ON t.id = ci.tenant_id
         WHERE ci.template_scope = 'platform' AND ci.archived_at IS NULL
         ORDER BY t.name, t.id, ci.id
    $$;
REVOKE ALL ON FUNCTION agent_connector_pins() FROM PUBLIC;
REVOKE ALL ON FUNCTION agent_connector_pins() FROM agent_app;
GRANT EXECUTE ON FUNCTION agent_connector_pins() TO agent_platform;

-- Consume every pending authorization-code connect state of one instance of the caller's tenant (0262). The state
-- table is platform class (no agent_app grant), so the archive's tenant-scoped transaction calls this definer. It
-- answers the number of rows consumed.
CREATE OR REPLACE FUNCTION agent_connector_oauth_state_consume(p_instance text)
    RETURNS integer
    LANGUAGE plpgsql SECURITY DEFINER
    SET search_path = pg_catalog, public, pg_temp
    AS $$
DECLARE
    t uuid := app_current_tenant();
    n integer;
BEGIN
    IF t IS NULL THEN
        RAISE EXCEPTION 'tenant_not_found'
            USING DETAIL = 'agent_connector_oauth_state_consume needs app.current_tenant';
    END IF;
    UPDATE connector_oauth_state
       SET consumed_at = now()
     WHERE tenant_id = t AND instance_id = p_instance AND consumed_at IS NULL;
    GET DIAGNOSTICS n = ROW_COUNT;
    RETURN n;
END $$;
REVOKE ALL ON FUNCTION agent_connector_oauth_state_consume(text) FROM PUBLIC;
GRANT EXECUTE ON FUNCTION agent_connector_oauth_state_consume(text) TO agent_app;

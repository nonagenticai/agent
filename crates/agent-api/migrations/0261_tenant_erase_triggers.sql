-- 0261 — the purge must erase a tenant that published. Its release history lives in tables whose guards raise on
-- DELETE (0126 `release_pack_leaf_immutable`, and the connector template guards on `tenant_connector_template` /
-- `tenant_connector_template_op`): they keep a stored snapshot immutable to the application, and they bind the
-- owner too. A whole-tenant erasure is the one operation that must remove that history.
--
-- The application roles hold no DELETE grant on those tables (only SELECT/INSERT), so the SECURITY DEFINER purge
-- is the only deleter in existence; its owner owns the tables and may disable a trigger. It disables the table's
-- own non-internal triggers for this transaction only, deletes, and re-enables them at once. Every ALTER is a
-- catalog change: it rolls back with the transaction and no other session ever observes it (the ACCESS EXCLUSIVE
-- lock is held to commit). Internal FK triggers stay ON, so a delete can never leave a dangling reference.
--
-- Live evidence (2026-12-01, tenant `agent-proof`): `DELETE FROM release_pack_leaf WHERE tenant_id = $1` raised
-- `release_snapshot_immutable` from PL/pgSQL function release_pack_leaf_immutable() line 3 at RAISE, leaving the
-- tenant archived with its journal `failed`. Forward-only.

CREATE OR REPLACE FUNCTION agent_tenant_purge(p_tenant uuid) RETURNS void
LANGUAGE plpgsql SECURITY DEFINER
SET search_path = public, pg_temp
AS $$
DECLARE
    t  text;
    tg record;
BEGIN
    UPDATE jobs SET current_release_id = NULL WHERE tenant_id = p_tenant;
    FOREACH t IN ARRAY agent_tenant_tables() LOOP
        IF EXISTS (
            SELECT 1 FROM pg_class c JOIN pg_namespace n ON n.oid = c.relnamespace
             WHERE n.nspname = 'public' AND c.relname = t AND c.relkind IN ('r', 'p')
        ) THEN
            -- Only this table's own user-defined triggers; the FK checks are internal triggers and stay on.
            FOR tg IN
                SELECT tgname FROM pg_trigger
                 WHERE tgrelid = format('public.%I', t)::regclass AND NOT tgisinternal
            LOOP
                EXECUTE format('ALTER TABLE %I DISABLE TRIGGER %I', t, tg.tgname);
            END LOOP;
            EXECUTE format('DELETE FROM %I WHERE tenant_id = $1', t) USING p_tenant;
            FOR tg IN
                SELECT tgname FROM pg_trigger
                 WHERE tgrelid = format('public.%I', t)::regclass AND NOT tgisinternal
            LOOP
                EXECUTE format('ALTER TABLE %I ENABLE TRIGGER %I', t, tg.tgname);
            END LOOP;
        END IF;
    END LOOP;
    DELETE FROM tenants WHERE id = p_tenant;
END
$$;
REVOKE ALL ON FUNCTION agent_tenant_purge(uuid) FROM PUBLIC;
REVOKE ALL ON FUNCTION agent_tenant_purge(uuid) FROM agent_app;
GRANT EXECUTE ON FUNCTION agent_tenant_purge(uuid) TO agent_platform;

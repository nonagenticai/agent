-- 0305 — the cross-tenant job selection read for procedure write-time validation (issue #251 Part B). Forward-only.
--
-- `jobs` and `job_target` are RLS-scoped (0033, 0047) and granted to `agent_app` only; `agent_platform`, which
-- writes platform layer rows (`platform::db::rows::write_revision`), can read neither. Procedure write-time
-- validation enumerates every stored selection that can fold the written layer, so — like
-- `agent_template_pins_all()` (0043) — this is one narrow SECURITY DEFINER read function owned by the migration
-- owner (which bypasses RLS on its own tables), EXECUTE for `agent_platform` only. `selection` is
-- `job_target.selection` (not the job layer's template default); `pins` is `jobs.pins` (the compile derives the
-- `job/<key>` layer from it).
CREATE FUNCTION agent_job_selections_all()
    RETURNS TABLE (
        tenant_id uuid, job_id uuid, job_key text, selection jsonb, pins jsonb
    )
    LANGUAGE sql STABLE SECURITY DEFINER
    SET search_path = pg_catalog, public, pg_temp
    AS $$
        SELECT j.tenant_id, j.id, j.key, t.selection, j.pins
          FROM jobs j
          LEFT JOIN job_target t ON t.tenant_id = j.tenant_id AND t.job_id = j.id
         ORDER BY j.tenant_id, j.key, j.id
    $$;
REVOKE ALL ON FUNCTION agent_job_selections_all() FROM PUBLIC;
REVOKE ALL ON FUNCTION agent_job_selections_all() FROM agent_app;
GRANT EXECUTE ON FUNCTION agent_job_selections_all() TO agent_platform;

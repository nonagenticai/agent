-- 0268 — a job's repoint (owner 2026-12-14): a job that has NEVER released may move onto another tagged template.
--
-- `release_baseline` rows are immutable by trigger (0044) and `agent_app` holds SELECT, INSERT only, so the repoint's
-- rebase cannot delete them itself. This definer does exactly that, after re-checking the invariant the route holds —
-- the job has no release — under its own statement, so a caller that skipped the route still cannot erase a released
-- job's baseline. Forward-only.

CREATE OR REPLACE FUNCTION agent_job_baseline_reset(p_tenant uuid, p_job uuid) RETURNS void
    LANGUAGE plpgsql SECURITY DEFINER
    SET search_path = pg_catalog, public, pg_temp
    AS $$
BEGIN
    IF NOT EXISTS (
        SELECT 1 FROM jobs j
         WHERE j.tenant_id = p_tenant AND j.id = p_job
           AND j.current_release_id IS NULL
           AND NOT EXISTS (SELECT 1 FROM job_release r
                            WHERE r.tenant_id = p_tenant AND r.job_id = p_job)
    ) THEN
        RAISE EXCEPTION 'job_not_repointable';
    END IF;
    DELETE FROM release_baseline WHERE tenant_id = p_tenant AND job_id = p_job;
    UPDATE jobs SET baseline_kinds = NULL WHERE tenant_id = p_tenant AND id = p_job;
END $$;

REVOKE ALL ON FUNCTION agent_job_baseline_reset(uuid, uuid) FROM PUBLIC;
GRANT EXECUTE ON FUNCTION agent_job_baseline_reset(uuid, uuid) TO agent_app;

-- 0269 — a job's archive (owner 2026-12-14): soft-retire a job that is no longer served. The row and every history
-- row stay (a hard delete is impossible: ~50 NO ACTION foreign keys, and `agent_app` holds no DELETE); what changes
-- is that the job is no longer addressable, served, bound or released.
--
-- Modelled on the tenant lifecycle (0032): `status` + `archived_at` with a pair CHECK, and a BEFORE UPDATE trigger
-- that makes the pair terminal — but ONLY for those two columns, because `agent_tenant_purge()` updates
-- `jobs.current_release_id` on its way to deleting a tenant's rows.
--
-- Every definer that hands a job to a caller filters on `status = 'active'`, so an archived job leaves the runtime
-- scopes, the connector inbound path, the cut queue and the platform job count without any companion write.
-- Forward-only.

ALTER TABLE jobs ADD COLUMN IF NOT EXISTS status      text NOT NULL DEFAULT 'active';
ALTER TABLE jobs ADD COLUMN IF NOT EXISTS archived_at timestamptz;
ALTER TABLE jobs
    DROP CONSTRAINT IF EXISTS jobs_status_check,
    ADD CONSTRAINT jobs_status_check CHECK (status IN ('active', 'archived')),
    DROP CONSTRAINT IF EXISTS jobs_archived_at_check,
    ADD CONSTRAINT jobs_archived_at_check CHECK ((status = 'archived') = (archived_at IS NOT NULL));

CREATE OR REPLACE FUNCTION jobs_guard() RETURNS trigger
    LANGUAGE plpgsql
    SET search_path = pg_catalog, public, pg_temp
    AS $$
BEGIN
    IF OLD.status = 'archived'
       AND (NEW.status IS DISTINCT FROM OLD.status OR NEW.archived_at IS DISTINCT FROM OLD.archived_at) THEN
        RAISE EXCEPTION 'job_archived';
    END IF;
    RETURN NEW;
END $$;
DROP TRIGGER IF EXISTS jobs_guard ON jobs;
CREATE TRIGGER jobs_guard BEFORE UPDATE ON jobs
    FOR EACH ROW EXECUTE FUNCTION jobs_guard();

-- 0065's definition, with archived jobs out of the runtime scopes.
CREATE OR REPLACE FUNCTION agent_all_scopes()
    RETURNS TABLE (tenant_id uuid, job_id uuid, job_key text, env text)
    LANGUAGE sql STABLE SECURITY DEFINER
    SET search_path = public, pg_temp
    AS $$
        SELECT j.tenant_id, j.id, j.key, e.env
          FROM jobs j
          JOIN tenants t ON t.id = j.tenant_id
         CROSS JOIN (VALUES ('prod'), ('test')) AS e (env)
         WHERE t.status = 'active' AND j.status = 'active'
         ORDER BY j.tenant_id, j.key, e.env
    $$;

-- 0120's definition, with archived jobs out of the connector inbound path.
CREATE OR REPLACE FUNCTION agent_connector_bindings()
    RETURNS TABLE (id uuid, tenant_id uuid, job_id uuid, job_key text, env text, kind text, side text,
                   external_id text, label text, settings jsonb, secret_enc bytea, secret_nonce bytea,
                   secret_fpr text, secret_dek_version integer)
    LANGUAGE sql STABLE SECURITY DEFINER
    SET search_path = public, pg_temp
    AS $$
        SELECT b.id, b.tenant_id, b.job_id, j.key, b.env, b.kind, b.side, b.external_id, b.label, b.settings,
               b.secret_enc, b.secret_nonce, b.secret_fpr, b.secret_dek_version
          FROM connector_bindings b
          JOIN jobs j ON j.tenant_id = b.tenant_id AND j.id = b.job_id
         WHERE b.enabled AND b.verified_at IS NOT NULL AND j.status = 'active'
         ORDER BY b.created_at, b.id
    $$;

-- 0259's definitions, with archived jobs out of the cut queue.
CREATE OR REPLACE FUNCTION release_cut_open() RETURNS TABLE (id uuid, tenant_id uuid, job_id uuid)
LANGUAGE sql STABLE SECURITY DEFINER
SET search_path = pg_catalog, public, pg_temp
AS $$
    SELECT c.id, c.tenant_id, c.job_id
      FROM release_cut c
      JOIN jobs j ON j.id = c.job_id AND j.status = 'active'
     WHERE c.state IN ('queued', 'running')
       AND (c.leased_until IS NULL OR c.leased_until < now())
       AND c.attempts < 3
     ORDER BY c.created_at, c.id
$$;

CREATE OR REPLACE FUNCTION release_cut_claim(p_id uuid, p_owner text, p_ttl_secs integer) RETURNS boolean
LANGUAGE sql VOLATILE SECURITY DEFINER
SET search_path = pg_catalog, public, pg_temp
AS $$
    WITH u AS (
        UPDATE release_cut
           SET state = 'running', phase = 'preparing', attempts = attempts + 1,
               lease_owner = p_owner, leased_until = now() + make_interval(secs => p_ttl_secs),
               heartbeat_at = now(), updated_at = now()
         WHERE id = p_id AND state IN ('queued', 'running') AND attempts < 3
           AND (leased_until IS NULL OR leased_until < now())
           AND EXISTS (SELECT 1 FROM jobs j WHERE j.id = release_cut.job_id AND j.status = 'active')
        RETURNING 1)
    SELECT EXISTS (SELECT 1 FROM u)
$$;

-- 0039's definition, with the platform job count excluding archived jobs.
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
                 WHERE o.tenant_id = t.id AND o.status IN ('pending', 'in_flight')),
               (SELECT count(*) FROM provision_outbox o WHERE o.tenant_id = t.id AND o.status = 'failed'),
               (SELECT count(*) FROM provision_outbox o WHERE o.tenant_id = t.id AND o.status = 'dead'),
               COALESCE((
                   SELECT jsonb_agg(jsonb_build_object('target', l.target, 'status', l.status::text,
                                                       'last_error_code', l.last_error_code) ORDER BY l.target)
                     FROM (SELECT DISTINCT ON (o.target) o.target, o.status, o.last_error_code
                             FROM provision_outbox o
                            WHERE o.tenant_id = t.id
                            ORDER BY o.target, o.created_at DESC, o.id DESC) l
               ), '[]'::jsonb)
          FROM tenants t
         ORDER BY t.name, t.id
    $$;

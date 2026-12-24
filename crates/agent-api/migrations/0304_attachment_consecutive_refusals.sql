-- 0304 — consecutive archived-stored-refusal counter for the attachment sweep.
--
-- The archived-tenant terminal rule needs a streak of consecutive 401/403 refusals from the archived stored
-- credential, not the lifetime `attempts` (which also counts bearer-mint failures, artifact-service 5xx and earlier
-- active-window failures). `refusal_attempts` increments only when an archived stored credential is refused and the
-- settle stays pending; any non-refusal failure (`*_failed`) resets it to 0 and a successful/retained settle drops
-- the row. Forward-only (pre-prod); the due functions gain the new column, so they are dropped and recreated.

ALTER TABLE conversation_attachment_tombstone
    ADD COLUMN IF NOT EXISTS refusal_attempts integer NOT NULL DEFAULT 0 CHECK (refusal_attempts >= 0);
ALTER TABLE conversation_attachment_upload_intent
    ADD COLUMN IF NOT EXISTS refusal_attempts integer NOT NULL DEFAULT 0 CHECK (refusal_attempts >= 0);

DROP FUNCTION IF EXISTS agent_attachment_tombstones_due(integer);
CREATE FUNCTION agent_attachment_tombstones_due(p_limit integer)
    RETURNS TABLE (tenant_id uuid, artifact_id uuid, attempts integer, refusal_attempts integer)
    LANGUAGE sql STABLE SECURITY DEFINER
    SET search_path = public, pg_temp
    AS $$
        SELECT t.tenant_id, t.artifact_id, t.attempts, t.refusal_attempts
          FROM conversation_attachment_tombstone t
         WHERE t.last_error_at IS NULL
            OR t.last_error_at < now() - LEAST(interval '1 hour', interval '30 seconds' * power(2::float8, LEAST(t.attempts, 7)::float8))
         ORDER BY t.created_at
         LIMIT GREATEST(p_limit, 0)
    $$;
REVOKE ALL ON FUNCTION agent_attachment_tombstones_due(integer) FROM PUBLIC;
GRANT EXECUTE ON FUNCTION agent_attachment_tombstones_due(integer) TO agent_app;

DROP FUNCTION IF EXISTS agent_attachment_intents_due(integer);
CREATE FUNCTION agent_attachment_intents_due(p_limit integer)
    RETURNS TABLE (tenant_id uuid, attachment_id uuid, attempts integer, refusal_attempts integer)
    LANGUAGE sql STABLE SECURITY DEFINER
    SET search_path = public, pg_temp
    AS $$
        SELECT i.tenant_id, i.attachment_id, i.attempts, i.refusal_attempts
          FROM conversation_attachment_upload_intent i
         WHERE i.created_at < now() - interval '15 minutes'
           AND (i.last_error_at IS NULL
                OR i.last_error_at < now() - LEAST(interval '1 hour', interval '30 seconds' * power(2::float8, LEAST(i.attempts, 7)::float8)))
         ORDER BY i.created_at
         LIMIT GREATEST(p_limit, 0)
    $$;
REVOKE ALL ON FUNCTION agent_attachment_intents_due(integer) FROM PUBLIC;
GRANT EXECUTE ON FUNCTION agent_attachment_intents_due(integer) TO agent_app;

-- A non-refusal failure resets the consecutive archived-refusal streak.
CREATE OR REPLACE FUNCTION agent_attachment_tombstone_failed(p_tenant uuid, p_artifact uuid)
    RETURNS void
    LANGUAGE sql VOLATILE SECURITY DEFINER
    SET search_path = public, pg_temp
    AS $$
        UPDATE conversation_attachment_tombstone
           SET attempts = attempts + 1, refusal_attempts = 0, last_error_at = now()
         WHERE tenant_id = p_tenant AND artifact_id = p_artifact
    $$;
REVOKE ALL ON FUNCTION agent_attachment_tombstone_failed(uuid, uuid) FROM PUBLIC;
GRANT EXECUTE ON FUNCTION agent_attachment_tombstone_failed(uuid, uuid) TO agent_app;

-- An archived stored credential was permanently refused and the settle stays pending: count the consecutive refusal.
DROP FUNCTION IF EXISTS agent_attachment_tombstone_refused(uuid, uuid);
CREATE FUNCTION agent_attachment_tombstone_refused(p_tenant uuid, p_artifact uuid)
    RETURNS void
    LANGUAGE sql VOLATILE SECURITY DEFINER
    SET search_path = public, pg_temp
    AS $$
        UPDATE conversation_attachment_tombstone
           SET attempts = attempts + 1, refusal_attempts = refusal_attempts + 1, last_error_at = now()
         WHERE tenant_id = p_tenant AND artifact_id = p_artifact
    $$;
REVOKE ALL ON FUNCTION agent_attachment_tombstone_refused(uuid, uuid) FROM PUBLIC;
GRANT EXECUTE ON FUNCTION agent_attachment_tombstone_refused(uuid, uuid) TO agent_app;

CREATE OR REPLACE FUNCTION agent_attachment_intent_failed(p_tenant uuid, p_attachment uuid)
    RETURNS void
    LANGUAGE sql VOLATILE SECURITY DEFINER
    SET search_path = public, pg_temp
    AS $$
        UPDATE conversation_attachment_upload_intent
           SET attempts = attempts + 1, refusal_attempts = 0, last_error_at = now()
         WHERE tenant_id = p_tenant AND attachment_id = p_attachment
    $$;
REVOKE ALL ON FUNCTION agent_attachment_intent_failed(uuid, uuid) FROM PUBLIC;
GRANT EXECUTE ON FUNCTION agent_attachment_intent_failed(uuid, uuid) TO agent_app;

DROP FUNCTION IF EXISTS agent_attachment_intent_refused(uuid, uuid);
CREATE FUNCTION agent_attachment_intent_refused(p_tenant uuid, p_attachment uuid)
    RETURNS void
    LANGUAGE sql VOLATILE SECURITY DEFINER
    SET search_path = public, pg_temp
    AS $$
        UPDATE conversation_attachment_upload_intent
           SET attempts = attempts + 1, refusal_attempts = refusal_attempts + 1, last_error_at = now()
         WHERE tenant_id = p_tenant AND attachment_id = p_attachment
    $$;
REVOKE ALL ON FUNCTION agent_attachment_intent_refused(uuid, uuid) FROM PUBLIC;
GRANT EXECUTE ON FUNCTION agent_attachment_intent_refused(uuid, uuid) TO agent_app;

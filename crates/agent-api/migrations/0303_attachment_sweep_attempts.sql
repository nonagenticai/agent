-- 0303 — the attachment sweep due lists include `attempts`.
--
-- Bounded retry for an archived tenant's permanently-refused (401/403) stored credential: the sweep needs the row's
-- prior failed-attempt count to settle as terminal-retained only after N consecutive refusals, instead of trusting a
-- single 401/403 that artifact_service can also emit during a transient licence-introspection outage. Forward-only
-- (pre-prod); the return type gains one column, so each function is dropped and recreated. Existing callers that
-- select named columns keep working; the sweep selects the new column.

DROP FUNCTION IF EXISTS agent_attachment_tombstones_due(integer);
CREATE FUNCTION agent_attachment_tombstones_due(p_limit integer)
    RETURNS TABLE (tenant_id uuid, artifact_id uuid, attempts integer)
    LANGUAGE sql STABLE SECURITY DEFINER
    SET search_path = public, pg_temp
    AS $$
        SELECT t.tenant_id, t.artifact_id, t.attempts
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
    RETURNS TABLE (tenant_id uuid, attachment_id uuid, attempts integer)
    LANGUAGE sql STABLE SECURITY DEFINER
    SET search_path = public, pg_temp
    AS $$
        SELECT i.tenant_id, i.attachment_id, i.attempts
          FROM conversation_attachment_upload_intent i
         WHERE i.created_at < now() - interval '15 minutes'
           AND (i.last_error_at IS NULL
                OR i.last_error_at < now() - LEAST(interval '1 hour', interval '30 seconds' * power(2::float8, LEAST(i.attempts, 7)::float8)))
         ORDER BY i.created_at
         LIMIT GREATEST(p_limit, 0)
    $$;
REVOKE ALL ON FUNCTION agent_attachment_intents_due(integer) FROM PUBLIC;
GRANT EXECUTE ON FUNCTION agent_attachment_intents_due(integer) TO agent_app;

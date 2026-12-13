-- 0273 — Poppy retention (spec §5.3/§9, chat-bridge `purgeExpired`): one hourly sweep across tenants.
-- RLS confines a plain DELETE to one tenant, so the sweep is a SECURITY DEFINER function (the same
-- shape as agent_member_session_sweep): expired replay rows, old request records, old feedback, and
-- Session rows a day past their lifetime (which could only answer session_ended). The client cache
-- row is refetched on next use, so a row stale for a day is dropped.
CREATE OR REPLACE FUNCTION agent_poppy_sweep(p_request_days int, p_session_days int)
    RETURNS bigint
    LANGUAGE plpgsql SECURITY DEFINER
    SET search_path = public, pg_temp
    AS $$
DECLARE
    n bigint;
BEGIN
    DELETE FROM poppy_jti WHERE expires_at < now();
    GET DIAGNOSTICS n = ROW_COUNT;
    DELETE FROM poppy_request
     WHERE created_at < now() - make_interval(days => greatest(p_request_days, 1));
    DELETE FROM poppy_feedback WHERE created_at < now() - interval '365 days';
    DELETE FROM poppy_sessions
     WHERE expires_at < now() - make_interval(days => greatest(p_session_days, 1));
    DELETE FROM poppy_clients WHERE expires_at < now() - interval '1 day';
    RETURN n;
END $$;
REVOKE ALL ON FUNCTION agent_poppy_sweep(int, int) FROM PUBLIC;
GRANT EXECUTE ON FUNCTION agent_poppy_sweep(int, int) TO agent_app;

-- 0309 — cross-tenant worker-thread → binding lookup for the edge's staff path (issue #275, Telegram worker connector).
--
-- The edge is DB-less. One Telegram bot can serve several jobs in one forum supergroup, and a staff reply in a
-- forum topic names only the thread (`{chat}:{thread}`): the edge asks core which worker binding the thread belongs
-- to. `handover::try_notify` stores the opening binding id in the worker ref's `route.binding_id`, so the lookup
-- reads `channel_conversation_refs` (RLS-scoped, 0121) through this one narrow SECURITY DEFINER function (owned by
-- the migration owner, which bypasses RLS on its own tables). EXECUTE for `agent_app` only. Forward-only.

CREATE FUNCTION agent_worker_thread_binding(p_channel text, p_thread text)
    RETURNS TABLE (tenant_id uuid, job_id uuid, binding_id uuid, conversation_id text, item_id text)
    LANGUAGE sql STABLE SECURITY DEFINER
    SET search_path = pg_catalog, public, pg_temp
    AS $$
        SELECT r.tenant_id, r.job_id, (r.route->>'binding_id')::uuid, r.conversation_id, r.item_id
          FROM channel_conversation_refs r
         WHERE r.channel = p_channel
           AND r.side = 'worker'
           AND r.external_id = p_thread
           AND r.route->>'binding_id' ~* '^[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}$'
         LIMIT 1
    $$;
REVOKE ALL ON FUNCTION agent_worker_thread_binding(text, text) FROM PUBLIC;
GRANT EXECUTE ON FUNCTION agent_worker_thread_binding(text, text) TO agent_app;

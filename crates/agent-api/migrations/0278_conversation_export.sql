-- 0278 — conversation export to the conveyor transcript store (web presence).
--
-- `conversation_export_target` names the agent (tenant, job) pairs whose conversations are mirrored into a
-- conveyor tenant (`conveyor_tenant_id`). Operator data: no rows by default, so nothing is exported until a
-- job is explicitly mapped. `conversation_export_outbox` is the durable queue: every customer/agent/staff
-- message of a mapped job is queued in the same transaction that stores it, and one worker per replica
-- claims due rows through `agent_claim_conversation_export` (SECURITY DEFINER, the 0206 claim shape) and
-- imports them with `conversations.upsert` + `conversations.import_turns`. An export failure never fails the
-- customer turn; the row stays pending and is retried with backoff.

CREATE SEQUENCE IF NOT EXISTS conversation_export_seq;

CREATE TABLE IF NOT EXISTS conversation_export_target (
    tenant_id          uuid NOT NULL DEFAULT app_current_tenant() REFERENCES tenants (id),
    job_id             uuid NOT NULL,
    conveyor_tenant_id uuid NOT NULL,
    created_at         timestamptz NOT NULL DEFAULT now(),
    PRIMARY KEY (tenant_id, job_id),
    CONSTRAINT conversation_export_target_job FOREIGN KEY (tenant_id, job_id) REFERENCES jobs (tenant_id, id)
);
ALTER TABLE conversation_export_target ENABLE ROW LEVEL SECURITY;
DROP POLICY IF EXISTS tenant_isolation ON conversation_export_target;
CREATE POLICY tenant_isolation ON conversation_export_target FOR ALL
    USING (tenant_id = app_current_tenant()) WITH CHECK (tenant_id = app_current_tenant());
GRANT SELECT ON conversation_export_target TO agent_app;
GRANT SELECT ON conversation_export_target TO agent_runtime;

CREATE TABLE IF NOT EXISTS conversation_export_outbox (
    id              bigint GENERATED ALWAYS AS IDENTITY PRIMARY KEY,
    tenant_id       uuid NOT NULL DEFAULT app_current_tenant() REFERENCES tenants (id),
    job_id          uuid NOT NULL,
    conversation_id text NOT NULL,
    message_id      uuid NOT NULL,
    seq             bigint NOT NULL,
    role            text NOT NULL,
    body            text NOT NULL,
    at_ms           bigint NOT NULL,
    state           text NOT NULL DEFAULT 'pending' CHECK (state IN ('pending', 'sent', 'failed')),
    due_at          timestamptz NOT NULL DEFAULT now(),
    claim           uuid,
    attempts        integer NOT NULL DEFAULT 0,
    last_error      text,
    created_at      timestamptz NOT NULL DEFAULT now(),
    sent_at         timestamptz,
    UNIQUE (tenant_id, job_id, conversation_id, message_id),
    CONSTRAINT conversation_export_outbox_job FOREIGN KEY (tenant_id, job_id) REFERENCES jobs (tenant_id, id)
);
CREATE INDEX IF NOT EXISTS conversation_export_outbox_due
    ON conversation_export_outbox (due_at, id) WHERE state = 'pending';
ALTER TABLE conversation_export_outbox ENABLE ROW LEVEL SECURITY;
DROP POLICY IF EXISTS tenant_isolation ON conversation_export_outbox;
CREATE POLICY tenant_isolation ON conversation_export_outbox FOR ALL
    USING (tenant_id = app_current_tenant()) WITH CHECK (tenant_id = app_current_tenant());
DROP POLICY IF EXISTS job_scope ON conversation_export_outbox;
CREATE POLICY job_scope ON conversation_export_outbox AS RESTRICTIVE FOR ALL
    USING (app_current_job() IS NULL OR job_id = app_current_job())
    WITH CHECK (app_current_job() IS NULL OR job_id = app_current_job());
GRANT SELECT, INSERT, UPDATE ON conversation_export_outbox TO agent_app;
GRANT SELECT, INSERT, UPDATE ON conversation_export_outbox TO agent_runtime;
GRANT USAGE ON SEQUENCE conversation_export_seq TO agent_app;
GRANT USAGE ON SEQUENCE conversation_export_seq TO agent_runtime;

CREATE OR REPLACE FUNCTION agent_claim_conversation_export(p_limit integer, p_lease_secs integer)
    RETURNS TABLE (
        tenant_id uuid, job_id uuid, conversation_id text, message_id uuid, seq bigint,
        role text, body text, at_ms bigint, conveyor_tenant_id uuid, claim uuid, attempts integer
    )
    LANGUAGE plpgsql VOLATILE SECURITY DEFINER
    SET search_path = public, pg_temp
    AS $$
#variable_conflict use_column
BEGIN
    IF p_limit IS NULL OR p_limit < 1 OR p_limit > 1000 THEN
        RAISE EXCEPTION 'agent_claim_conversation_export: limit must be 1..1000' USING ERRCODE = '22023';
    END IF;
    IF p_lease_secs IS NULL OR p_lease_secs < 1 OR p_lease_secs > 3600 THEN
        RAISE EXCEPTION 'agent_claim_conversation_export: lease must be 1..3600 s' USING ERRCODE = '22023';
    END IF;
    RETURN QUERY
        WITH due AS (
            SELECT o.id
              FROM conversation_export_outbox o
             WHERE o.state = 'pending' AND o.due_at <= now()
             ORDER BY o.due_at, o.id
             LIMIT p_limit
             FOR UPDATE SKIP LOCKED
        ),
        claimed AS (
            UPDATE conversation_export_outbox o
               SET claim = gen_random_uuid(),
                   due_at = now() + make_interval(secs => p_lease_secs),
                   attempts = o.attempts + 1
              FROM due
             WHERE o.id = due.id
            RETURNING o.tenant_id, o.job_id, o.conversation_id, o.message_id, o.seq, o.role, o.body,
                      o.at_ms, o.claim, o.attempts
        )
        SELECT c.tenant_id, c.job_id, c.conversation_id, c.message_id, c.seq, c.role, c.body,
               c.at_ms, t.conveyor_tenant_id, c.claim, c.attempts
          FROM claimed c
          JOIN conversation_export_target t
            ON t.tenant_id = c.tenant_id AND t.job_id = c.job_id
         ORDER BY c.seq;
END;
$$;

GRANT EXECUTE ON FUNCTION agent_claim_conversation_export(integer, integer) TO agent_app;
GRANT EXECUTE ON FUNCTION agent_claim_conversation_export(integer, integer) TO agent_runtime;

-- 0287 — durable outbox for the handover CRM card (`crm_record_handover`), and its retry state on the item.
-- Forward-only (pre-prod), drift-tolerant.
--
-- A handover item of a job mapped in `conversation_export_target` is queued `crm_state = 'pending'` in the item's
-- own row when it reaches `handover::notify_workers`; the item's request tries it once and one sweeper per replica
-- drains the rest across tenants through `agent_claim_handover_crm` (SECURITY DEFINER, the 0206 claim shape). An
-- attempt is leased (`crm_due_at`, `crm_claim`) before the MCP call and its outcome is written only while the claim
-- token is still the row's, so two sweepers never record one card twice; the MCP tool is idempotent on the
-- conversation and handover id so a retry finishes a partial write. States: pending -> sent (crm_recorded_at set) |
-- failed (permanent refusal or attempts exhausted). The runtime role gets UPDATE on the six outbox columns only
-- (the orchestrator/runner queues and tries a card from its runtime transaction), never on the item's state.

ALTER TABLE agent_handover_items
    ADD COLUMN IF NOT EXISTS crm_state text,
    ADD COLUMN IF NOT EXISTS crm_due_at timestamptz,
    ADD COLUMN IF NOT EXISTS crm_claim uuid,
    ADD COLUMN IF NOT EXISTS crm_attempts integer NOT NULL DEFAULT 0,
    ADD COLUMN IF NOT EXISTS crm_error text,
    ADD COLUMN IF NOT EXISTS crm_recorded_at timestamptz;

ALTER TABLE agent_handover_items DROP CONSTRAINT IF EXISTS agent_handover_items_crm_check;
ALTER TABLE agent_handover_items ADD CONSTRAINT agent_handover_items_crm_check CHECK (
    crm_state IS NULL
    OR (crm_state IN ('pending', 'sent', 'failed')
        AND (crm_state = 'pending') = (crm_due_at IS NOT NULL)
        AND (crm_state = 'sent') = (crm_recorded_at IS NOT NULL))
);

CREATE INDEX IF NOT EXISTS agent_handover_items_crm_due
    ON agent_handover_items (crm_due_at) WHERE crm_state = 'pending';

GRANT UPDATE (crm_state, crm_due_at, crm_claim, crm_attempts, crm_error, crm_recorded_at)
    ON agent_handover_items TO agent_runtime;

CREATE OR REPLACE FUNCTION agent_claim_handover_crm(p_limit integer, p_lease_secs integer)
    RETURNS TABLE (tenant_id uuid, job_id uuid, item_id text, claim uuid, attempts integer)
    LANGUAGE plpgsql VOLATILE SECURITY DEFINER
    SET search_path = public, pg_temp
    AS $$
#variable_conflict use_column
BEGIN
    IF p_limit IS NULL OR p_limit < 1 OR p_limit > 1000 THEN
        RAISE EXCEPTION 'agent_claim_handover_crm: limit must be 1..1000' USING ERRCODE = '22023';
    END IF;
    IF p_lease_secs IS NULL OR p_lease_secs < 1 OR p_lease_secs > 3600 THEN
        RAISE EXCEPTION 'agent_claim_handover_crm: lease must be 1..3600 s' USING ERRCODE = '22023';
    END IF;
    RETURN QUERY
        WITH due AS (
            SELECT h.tenant_id AS tenant_id, h.job_id AS job_id, h.id AS id
              FROM agent_handover_items h
             WHERE h.crm_state = 'pending' AND h.crm_due_at <= now()
             ORDER BY h.crm_due_at, h.id
             LIMIT p_limit
               FOR UPDATE SKIP LOCKED
        )
        UPDATE agent_handover_items h
           SET crm_due_at = now() + make_interval(secs => p_lease_secs),
               crm_claim = gen_random_uuid(),
               crm_attempts = h.crm_attempts + 1
          FROM due
         WHERE h.tenant_id = due.tenant_id AND h.job_id = due.job_id AND h.id = due.id
        RETURNING h.tenant_id, h.job_id, h.id, h.crm_claim, h.crm_attempts;
END;
$$;
REVOKE ALL ON FUNCTION agent_claim_handover_crm(integer, integer) FROM PUBLIC;
GRANT EXECUTE ON FUNCTION agent_claim_handover_crm(integer, integer) TO agent_app;

-- 0313 — overdue handover reminder (issue #314): staff are told in the handover's Telegram topic when nobody answered
-- in time, once per item and at most once more (crate::conversations::overdue). Forward-only (pre-prod),
-- drift-tolerant (IF NOT EXISTS, CREATE OR REPLACE).
--
-- Order: it references only 0063's `agent_handover_items`, 0294's `tenants.demo` and the `agent_app` role. It adds
-- columns to `agent_handover_items`, so it runs after 0200, whose view lists that table's columns.
--
-- The state lives on the item: `overdue_at` = when it was first found overdue with the job open (stamped once, the
-- instant the metric counts it); `reminder_state` pending -> done (both reminders out) | failed (nowhere to post, or
-- refused); `reminder_due_at` NULL = the item's own `first_response_due`, else a later look (closed now, a retry, the
-- second reminder, or a lease). ONE sweeper per replica claims due items across tenants through
-- `agent_claim_handover_overdue(limit, lease_secs)` (SECURITY DEFINER, the 0206 claim shape), which returns ids only.
-- Production items of real (non-demo) tenants that no person answered and that are still open are the only ones claimed.

ALTER TABLE agent_handover_items
    ADD COLUMN IF NOT EXISTS overdue_at timestamptz,
    ADD COLUMN IF NOT EXISTS reminder_state text NOT NULL DEFAULT 'pending',
    ADD COLUMN IF NOT EXISTS reminder_due_at timestamptz,
    ADD COLUMN IF NOT EXISTS reminder_claim uuid,
    ADD COLUMN IF NOT EXISTS reminder_attempts integer NOT NULL DEFAULT 0,
    ADD COLUMN IF NOT EXISTS reminders_sent integer NOT NULL DEFAULT 0,
    ADD COLUMN IF NOT EXISTS reminder_error text;

ALTER TABLE agent_handover_items DROP CONSTRAINT IF EXISTS agent_handover_items_reminder_check;
ALTER TABLE agent_handover_items ADD CONSTRAINT agent_handover_items_reminder_check CHECK (
    reminder_state IN ('pending', 'done', 'failed') AND reminders_sent BETWEEN 0 AND 2
);

-- Items that are already overdue or closed when this ships are not announced: no burst of old reminders.
UPDATE agent_handover_items
   SET reminder_state = 'done'
 WHERE reminder_state = 'pending' AND overdue_at IS NULL
   AND (closed_at IS NOT NULL OR first_response_at IS NOT NULL OR first_response_due <= now());

CREATE INDEX IF NOT EXISTS agent_handover_items_reminder_due
    ON agent_handover_items ((COALESCE(reminder_due_at, first_response_due)))
    WHERE reminder_state = 'pending' AND first_response_at IS NULL AND closed_at IS NULL AND env = 'prod';

CREATE OR REPLACE FUNCTION agent_claim_handover_overdue(p_limit integer, p_lease_secs integer)
    RETURNS TABLE (tenant_id uuid, job_id uuid, item_id text, claim uuid)
    LANGUAGE plpgsql VOLATILE SECURITY DEFINER
    SET search_path = public, pg_temp
    AS $$
#variable_conflict use_column
BEGIN
    IF p_limit IS NULL OR p_limit < 1 OR p_limit > 1000 THEN
        RAISE EXCEPTION 'agent_claim_handover_overdue: limit must be 1..1000' USING ERRCODE = '22023';
    END IF;
    IF p_lease_secs IS NULL OR p_lease_secs < 1 OR p_lease_secs > 3600 THEN
        RAISE EXCEPTION 'agent_claim_handover_overdue: lease must be 1..3600 s' USING ERRCODE = '22023';
    END IF;
    RETURN QUERY
        WITH due AS (
            SELECT h.tenant_id AS tenant_id, h.job_id AS job_id, h.id AS id
              FROM agent_handover_items h
             WHERE h.reminder_state = 'pending' AND h.env = 'prod'
               AND h.first_response_at IS NULL AND h.closed_at IS NULL
               AND COALESCE(h.reminder_due_at, h.first_response_due) <= now()
               AND NOT EXISTS (SELECT 1 FROM tenants t WHERE t.id = h.tenant_id AND t.demo)
             ORDER BY COALESCE(h.reminder_due_at, h.first_response_due), h.id
             LIMIT p_limit
               FOR UPDATE OF h SKIP LOCKED
        )
        UPDATE agent_handover_items h
           SET reminder_due_at = now() + make_interval(secs => p_lease_secs),
               reminder_claim = gen_random_uuid()
          FROM due
         WHERE h.tenant_id = due.tenant_id AND h.job_id = due.job_id AND h.id = due.id
        RETURNING h.tenant_id, h.job_id, h.id, h.reminder_claim;
END;
$$;
REVOKE ALL ON FUNCTION agent_claim_handover_overdue(integer, integer) FROM PUBLIC;
GRANT EXECUTE ON FUNCTION agent_claim_handover_overdue(integer, integer) TO agent_app;

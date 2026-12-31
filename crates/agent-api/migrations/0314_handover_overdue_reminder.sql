-- 0314 — overdue handover reminder (issue #314): staff are told in the handover's Telegram topic when nobody answered
-- in time, once per item and once more (crate::conversations::overdue); and which customer messages a request gate let
-- through (crate::conversations::recent). Forward-only (pre-prod), drift-tolerant (IF NOT EXISTS, CREATE OR REPLACE).
--
-- Order: it references 0060's `agent_case`, 0061's `conversation` and `conversation_message`, 0063's
-- `agent_handover_items`, 0214's `jobs.audience`, 0294's `tenants.demo` and the roles `agent_app` and `agent_runtime`.
-- It adds columns to `agent_handover_items`, so it runs after 0200, whose view lists that table's columns.
--
-- The state lives on the item: `overdue_at` = when it was first found overdue with the job open (stamped once, the
-- instant the metric counts it); `reminder_state` pending -> done (both reminders out) | failed (nowhere to post, or
-- refused); `reminder_due_at` NULL = the item's own `first_response_due`, or 4 hours after it was queued when its job
-- has no handover policy, else a later look (closed now, a retry, the second reminder, or a lease). ONE sweeper per
-- replica claims due items across tenants through `agent_claim_handover_overdue(limit, lease_secs)` (SECURITY DEFINER,
-- the 0206 claim shape), which returns ids only.
-- Production items of real (non-demo) tenants that no person answered, that are still open and that no staff test chat
-- raised are the only ones claimed.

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

-- Did a staff member's own test chat raise the item? A chat from the staff console, in Test or against the live release;
-- the staff chat of a job whose audience is the tenant's employees is a real conversation in Production. The ONE
-- definition: the claim below, the backfill, and the card staff read (crate::conversations::handover).
CREATE OR REPLACE FUNCTION agent_handover_staff_test(p_tenant uuid, p_job uuid, p_item text) RETURNS boolean
    LANGUAGE sql STABLE
    SET search_path = public, pg_temp
    AS $$
    SELECT EXISTS (
        SELECT 1
          FROM agent_handover_items h
          JOIN agent_case a
            ON a.tenant_id = h.tenant_id AND a.job_id = h.job_id AND a.case_id = h.case_id
          LEFT JOIN conversation v
            ON v.tenant_id = h.tenant_id AND v.job_id = h.job_id AND v.conversation_id = h.conversation_id
         WHERE h.tenant_id = p_tenant AND h.job_id = p_job AND h.id = p_item
           AND COALESCE(v.channel, a.channel) = 'staff'
           AND (h.env = 'test' OR NOT EXISTS (
                 SELECT 1 FROM jobs j
                  WHERE j.tenant_id = h.tenant_id AND j.id = h.job_id AND j.audience = 'employees')))
$$;
REVOKE ALL ON FUNCTION agent_handover_staff_test(uuid, uuid, text) FROM PUBLIC;
GRANT EXECUTE ON FUNCTION agent_handover_staff_test(uuid, uuid, text) TO agent_app, agent_runtime;

-- Items that are already overdue or closed when this ships are not announced: no burst of old reminders. Nor are
-- staff test chats.
UPDATE agent_handover_items
   SET reminder_state = 'done'
 WHERE reminder_state = 'pending' AND overdue_at IS NULL
   AND (closed_at IS NOT NULL OR first_response_at IS NOT NULL
        OR COALESCE(first_response_due, queued_at + interval '4 hours') <= now()
        OR agent_handover_staff_test(tenant_id, job_id, id));

CREATE INDEX IF NOT EXISTS agent_handover_items_reminder_due
    ON agent_handover_items (queued_at)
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
               AND COALESCE(h.reminder_due_at, h.first_response_due, h.queued_at + interval '4 hours') <= now()
               AND NOT EXISTS (SELECT 1 FROM tenants t WHERE t.id = h.tenant_id AND t.demo)
               AND NOT agent_handover_staff_test(h.tenant_id, h.job_id, h.id)
             ORDER BY COALESCE(h.reminder_due_at, h.first_response_due, h.queued_at + interval '4 hours'), h.id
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

-- A customer message a request gate let through (crate::turn::drain). NULL = never let through: a gate blocked it or
-- handed it over, a person had the conversation, it answered a parked question, or it is older than this column. Only
-- an admitted message may be given to a model again with a later one (crate::conversations::recent).
ALTER TABLE conversation_message ADD COLUMN IF NOT EXISTS admitted boolean;

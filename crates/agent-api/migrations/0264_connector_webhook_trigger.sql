-- 0264 — connector outbound webhooks: one `provision_outbox` delivery row per matching ACTIVE subscription of a new
-- case event (crate::connectors::webhooks; the subscription itself is 0263). The outbox is the delivery record, so
-- the drainer's lease, retry, backoff and dead-letter state apply unchanged; the sender registered for
-- `connector_webhook` reads the subscription back and signs a Standard Webhooks POST.
--
-- The trigger must never abort the turn that wrote the case event: the INSERT loop is wrapped in an exception handler
-- that only RAISEs a WARNING. The function is SECURITY DEFINER because the runtime role inserts case events but holds
-- no INSERT on `provision_outbox` (0035 grants it to agent_app only), and its role may not have INSERT on the
-- subscription table either; `SET search_path = public, pg_temp` pins what the definer body resolves.
--
-- `target` carries the subscription id (a uuid as text) instead of a fixed downstream name, and `op` gains
-- `connector_webhook`; both CHECKs are re-created forward-only and drift-tolerant (drop by name first).
ALTER TABLE provision_outbox DROP CONSTRAINT IF EXISTS provision_outbox_op_check;
ALTER TABLE provision_outbox ADD CONSTRAINT provision_outbox_op_check CHECK (op IN (
    'licence_ensure', 'licence_revoke', 'connections_put', 'store_ensure', 'store_delete', 'connector_webhook'
));
ALTER TABLE provision_outbox DROP CONSTRAINT IF EXISTS provision_outbox_target_check;
ALTER TABLE provision_outbox ADD CONSTRAINT provision_outbox_target_check CHECK (
    target IN ('licences', 'strata_rag', 'strata_ingest')
    OR target ~ '^[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}$'
);

-- One row per (event, ACTIVE subscription of the row's tenant and job) whose `events` carries the kind or `*`.
-- The payload is the delivery: the subscription, the event (kind, seq, job, case) and the case-event body. The
-- dedupe key names the event per subscription, so a replayed insert cannot queue the same delivery twice.
-- `event_id` is the case event's `seq` (case_event has no uuid id).
CREATE OR REPLACE FUNCTION connector_webhook_enqueue() RETURNS trigger
    LANGUAGE plpgsql SECURITY DEFINER
    SET search_path = public, pg_temp
    AS $$
BEGIN
    BEGIN
        INSERT INTO provision_outbox (tenant_id, target, op, dedupe_key, payload, created_by)
        SELECT NEW.tenant_id,
               s.id::text,
               'connector_webhook',
               'connector-webhook:' || s.id::text || ':' || NEW.seq::text,
               jsonb_build_object(
                   'subscription_id', s.id,
                   'event', NEW.kind,
                   'event_id', NEW.seq,
                   'job_id', NEW.job_id,
                   'case_id', NEW.case_id,
                   'body', NEW.body
               ),
               'system:connector-webhook'
          FROM connector_webhook_subscription s
         WHERE s.tenant_id = NEW.tenant_id
           AND s.job_id = NEW.job_id
           AND s.active
           AND ('*' = ANY (s.events) OR NEW.kind = ANY (s.events))
        ON CONFLICT DO NOTHING;
    EXCEPTION WHEN OTHERS THEN
        -- a webhook can never abort the turn that wrote the case event
        RAISE WARNING 'connector_webhook_enqueue failed for case_event % (%): %', NEW.seq, SQLSTATE, SQLERRM;
    END;
    RETURN NEW;
END
$$;
REVOKE ALL ON FUNCTION connector_webhook_enqueue() FROM PUBLIC;
GRANT EXECUTE ON FUNCTION connector_webhook_enqueue() TO agent_app, agent_runtime;

DROP TRIGGER IF EXISTS connector_webhook_enqueue ON case_event;
CREATE TRIGGER connector_webhook_enqueue AFTER INSERT ON case_event
    FOR EACH ROW EXECUTE FUNCTION connector_webhook_enqueue();

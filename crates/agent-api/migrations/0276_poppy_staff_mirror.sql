-- 0276 — Poppy sees a person's replies (spec §8.5): a staff message in a Poppy conversation is
-- mirrored into `poppy_event` as a company message authored by a human, so the agent's event log is
-- the whole conversation and keeps one identity `seq` for its cursor. Agent replies are recorded by
-- the turn path itself; only `staff` rows need mirroring.
CREATE OR REPLACE FUNCTION agent_poppy_mirror_staff() RETURNS trigger
    LANGUAGE plpgsql
    AS $$
BEGIN
    IF NEW.role = 'staff'
       AND EXISTS (
           SELECT 1 FROM poppy_conversation c
            WHERE c.tenant_id = NEW.tenant_id
              AND c.job_id = NEW.job_id
              AND c.conversation_id = NEW.conversation_id
       )
    THEN
        INSERT INTO poppy_event (tenant_id, job_id, conversation_id, kind, body)
        VALUES (
            NEW.tenant_id,
            NEW.job_id,
            NEW.conversation_id,
            'message',
            jsonb_build_object('message', jsonb_build_object(
                'id', 'msg_m' || NEW.message_id::text,
                'role', 'company',
                'author', jsonb_build_object('type', 'human'),
                'text', NEW.text
            ))
        );
    END IF;
    RETURN NEW;
END $$;

DROP TRIGGER IF EXISTS poppy_mirror_staff ON conversation_message;
CREATE TRIGGER poppy_mirror_staff
    AFTER INSERT ON conversation_message
    FOR EACH ROW
    EXECUTE FUNCTION agent_poppy_mirror_staff();

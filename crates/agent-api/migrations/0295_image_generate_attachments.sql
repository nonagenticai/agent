-- 0295 — agent-generated images as conversation attachments (`image.generate`, Jeveration through conveyor).
-- Forward-only (pre-prod), drift-tolerant like 0183/0200. Alters 0205's `conversation_attachment` (and 0223's
-- upload intents / tombstone outbox), so it applies after 0205/0223/0065.
--
-- The runner's built-in op stores the rendered PNG through the one attachment store (crate::attachments::store):
-- artifact_service holds the bytes (the runner presents a per-tenant minted `App::Agent` bearer — `agent_runtime`
-- cannot open the tenant's stored licence), `conversation_attachment` holds the metadata, linked to the agent
-- message the image is sent with. This migration:
--   1. admits `direction = 'agent'` (the file was generated and sent by the agent) in the direction CHECK and
--      carries the matching `created_by = 'agent'` rule in the created_by CHECK;
--   2. grants `agent_runtime` the writes that store needs: INSERT on the metadata row, UPDATE of `message_id` (the
--      link to the message) and `deleted_at` (the store's own access pattern), and EXECUTE on the 0223 definer
--      functions the store calls (upload intent open / close / discard and the tombstone queue).

ALTER TABLE conversation_attachment DROP CONSTRAINT IF EXISTS conversation_attachment_direction_check;
ALTER TABLE conversation_attachment ADD CONSTRAINT conversation_attachment_direction_check
    CHECK (direction IN ('staff', 'customer', 'agent'));

ALTER TABLE conversation_attachment DROP CONSTRAINT IF EXISTS conversation_attachment_created_by_check;
ALTER TABLE conversation_attachment ADD CONSTRAINT conversation_attachment_created_by_check
    CHECK (btrim(created_by) <> '' AND char_length(created_by) <= 200
           AND (direction <> 'customer' OR created_by = 'customer')
           AND (direction <> 'agent' OR created_by = 'agent'));

GRANT INSERT ON conversation_attachment TO agent_runtime;
GRANT UPDATE (message_id, deleted_at) ON conversation_attachment TO agent_runtime;

GRANT EXECUTE ON FUNCTION agent_attachment_intent_open(uuid, uuid) TO agent_runtime;
GRANT EXECUTE ON FUNCTION agent_attachment_intent_close(uuid, uuid) TO agent_runtime;
GRANT EXECUTE ON FUNCTION agent_attachment_intent_discard(uuid, uuid) TO agent_runtime;
GRANT EXECUTE ON FUNCTION agent_attachment_tombstone_queue(uuid, uuid) TO agent_runtime;

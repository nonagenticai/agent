-- 0296 — agent-generated images as conversation attachments (`image.generate`, Jeveration through conveyor).
-- Forward-only (pre-prod), drift-tolerant like 0183/0200. Alters 0205's `conversation_attachment` (and 0223's
-- upload intents / tombstone outbox), so it applies after 0205/0223/0065.
--
-- The runner's built-in op stores the rendered PNG through the one attachment store (crate::attachments::store):
-- artifact_service holds the bytes (the runner presents a per-tenant minted `App::Agent` bearer — `agent_runtime`
-- cannot open the tenant's stored licence), `conversation_attachment` holds the metadata, inserted already linked to
-- the agent message the image is sent with. This migration, least-privilege for the runtime role:
--   1. admits `direction = 'agent'` (the file was generated and sent by the agent) in the direction CHECK and
--      carries the matching `created_by = 'agent'` rule in the created_by CHECK;
--   2. grants `agent_runtime` SELECT on the one tenants column the quota check reads (`tenant_quota()`; 0224 added the
--      column after 0065's column list, so without this every runtime upload denies `attachment_quota_bytes`);
--   3. grants `agent_runtime` INSERT on the exact metadata columns the store names — never `tenant_id`/`job_id`
--      (the RLS defaults), never `deleted_at`, and NO table-wide INSERT and NO UPDATE/DELETE: the runtime cannot
--      relink or soft-delete an existing attachment, and the attachment is inserted with its `message_id` set;
--   4. grants `agent_runtime` EXECUTE only on tenant-bound wrappers for the 0223 intent/tombstone outbox. The
--      wrappers take NO tenant argument: they act on `app_current_tenant()` only and raise 42501 when the
--      transaction has no tenant context. The raw 0223 functions (which take an arbitrary tenant UUID) stay
--      `agent_app`-only, so the runtime can never touch another tenant's intents or tombstones.

ALTER TABLE conversation_attachment DROP CONSTRAINT IF EXISTS conversation_attachment_direction_check;
ALTER TABLE conversation_attachment ADD CONSTRAINT conversation_attachment_direction_check
    CHECK (direction IN ('staff', 'customer', 'agent'));

ALTER TABLE conversation_attachment DROP CONSTRAINT IF EXISTS conversation_attachment_created_by_check;
ALTER TABLE conversation_attachment ADD CONSTRAINT conversation_attachment_created_by_check
    CHECK (btrim(created_by) <> '' AND char_length(created_by) <= 200
           AND (direction <> 'customer' OR created_by = 'customer')
           AND (direction <> 'agent' OR created_by = 'agent'));

-- 2. The quota read (`tenants.attachment_quota_bytes`, 0224).
GRANT SELECT (attachment_quota_bytes) ON tenants TO agent_runtime;

-- 3. Column-level INSERT only: the store names these columns; tenant_id / job_id come from the RLS defaults and
--    deleted_at / created_at are never written by the runtime.
GRANT INSERT (id, conversation_id, message_id, direction, media_type, byte_size, sha256, display_name,
              artifact_id, width, height, created_by)
    ON conversation_attachment TO agent_runtime;

-- 4. Tenant-bound outbox wrappers (app_current_tenant() only, no tenant argument). The caller's transaction carries
--    `app.current_tenant` (begin_scoped / store::begin_job / the runner's begin); an unset context is refused.
CREATE OR REPLACE FUNCTION agent_attachment_intent_open_own(p_attachment uuid)
    RETURNS void
    LANGUAGE plpgsql VOLATILE SECURITY DEFINER
    SET search_path = public, pg_temp
    AS $$
    DECLARE
        t uuid := app_current_tenant();
    BEGIN
        IF t IS NULL THEN
            RAISE EXCEPTION 'no tenant context' USING ERRCODE = '42501';
        END IF;
        INSERT INTO conversation_attachment_upload_intent (tenant_id, attachment_id)
        VALUES (t, p_attachment)
        ON CONFLICT DO NOTHING;
    END
    $$;
REVOKE ALL ON FUNCTION agent_attachment_intent_open_own(uuid) FROM PUBLIC;
GRANT EXECUTE ON FUNCTION agent_attachment_intent_open_own(uuid) TO agent_app, agent_runtime;

CREATE OR REPLACE FUNCTION agent_attachment_intent_close_own(p_attachment uuid)
    RETURNS boolean
    LANGUAGE plpgsql VOLATILE SECURITY DEFINER
    SET search_path = public, pg_temp
    AS $$
    DECLARE
        t uuid := app_current_tenant();
        closed boolean;
    BEGIN
        IF t IS NULL THEN
            RAISE EXCEPTION 'no tenant context' USING ERRCODE = '42501';
        END IF;
        WITH d AS (
            DELETE FROM conversation_attachment_upload_intent
             WHERE tenant_id = t AND attachment_id = p_attachment AND claimed_at IS NULL
            RETURNING 1)
        SELECT EXISTS (SELECT 1 FROM d) INTO closed;
        RETURN closed;
    END
    $$;
REVOKE ALL ON FUNCTION agent_attachment_intent_close_own(uuid) FROM PUBLIC;
GRANT EXECUTE ON FUNCTION agent_attachment_intent_close_own(uuid) TO agent_app, agent_runtime;

CREATE OR REPLACE FUNCTION agent_attachment_intent_discard_own(p_attachment uuid)
    RETURNS void
    LANGUAGE plpgsql VOLATILE SECURITY DEFINER
    SET search_path = public, pg_temp
    AS $$
    DECLARE
        t uuid := app_current_tenant();
    BEGIN
        IF t IS NULL THEN
            RAISE EXCEPTION 'no tenant context' USING ERRCODE = '42501';
        END IF;
        DELETE FROM conversation_attachment_upload_intent
         WHERE tenant_id = t AND attachment_id = p_attachment;
    END
    $$;
REVOKE ALL ON FUNCTION agent_attachment_intent_discard_own(uuid) FROM PUBLIC;
GRANT EXECUTE ON FUNCTION agent_attachment_intent_discard_own(uuid) TO agent_app, agent_runtime;

CREATE OR REPLACE FUNCTION agent_attachment_tombstone_queue_own(p_artifact uuid)
    RETURNS void
    LANGUAGE plpgsql VOLATILE SECURITY DEFINER
    SET search_path = public, pg_temp
    AS $$
    DECLARE
        t uuid := app_current_tenant();
    BEGIN
        IF t IS NULL THEN
            RAISE EXCEPTION 'no tenant context' USING ERRCODE = '42501';
        END IF;
        INSERT INTO conversation_attachment_tombstone (tenant_id, artifact_id)
        VALUES (t, p_artifact)
        ON CONFLICT DO NOTHING;
    END
    $$;
REVOKE ALL ON FUNCTION agent_attachment_tombstone_queue_own(uuid) FROM PUBLIC;
GRANT EXECUTE ON FUNCTION agent_attachment_tombstone_queue_own(uuid) TO agent_app, agent_runtime;

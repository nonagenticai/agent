-- 0268 — A2UI surfaces per conversation (web presence): the cumulative envelopes a reconnect replays and an
-- inbound card action is validated against. Forward-only (pre-prod), drift-tolerant.
--
-- One row per (conversation, surface): `operations` is the surface's cumulative envelope list, base first, exactly
-- what the client renders. The table holds no rendered output and no model text: a surface is data, never HTML.

CREATE TABLE IF NOT EXISTS conversation_surface (
    tenant_id       uuid NOT NULL DEFAULT app_current_tenant() REFERENCES tenants (id),
    job_id          uuid NOT NULL DEFAULT app_current_job(),
    conversation_id text NOT NULL CHECK (btrim(conversation_id) <> '' AND char_length(conversation_id) <= 200),
    surface_id      text NOT NULL CHECK (btrim(surface_id) <> '' AND char_length(surface_id) <= 128),
    operations      jsonb NOT NULL CHECK (jsonb_typeof(operations) = 'array'),
    updated_at      timestamptz NOT NULL DEFAULT now(),
    PRIMARY KEY (tenant_id, job_id, conversation_id, surface_id),
    CONSTRAINT conversation_surface_conversation FOREIGN KEY (tenant_id, job_id, conversation_id)
        REFERENCES conversation (tenant_id, job_id, conversation_id) ON DELETE CASCADE
);
ALTER TABLE conversation_surface ENABLE ROW LEVEL SECURITY;
DROP POLICY IF EXISTS tenant_isolation ON conversation_surface;
CREATE POLICY tenant_isolation ON conversation_surface FOR ALL
    USING (tenant_id = app_current_tenant()) WITH CHECK (tenant_id = app_current_tenant());
DROP POLICY IF EXISTS job_scope ON conversation_surface;
CREATE POLICY job_scope ON conversation_surface AS RESTRICTIVE FOR ALL
    USING (app_current_job() IS NULL OR job_id = app_current_job())
    WITH CHECK (app_current_job() IS NULL OR job_id = app_current_job());
GRANT SELECT, INSERT, UPDATE, DELETE ON conversation_surface TO agent_app;
GRANT SELECT, INSERT, UPDATE, DELETE ON conversation_surface TO agent_runtime;

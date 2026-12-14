-- 0274 — Poppy task feedback (spec §9.3): the bounded report a Personal Agent files when a task
-- cannot be done. Kept as tenant data, never as model input: the report is somebody else's text.
CREATE TABLE IF NOT EXISTS poppy_feedback (
    id          uuid PRIMARY KEY DEFAULT uuidv7(),
    tenant_id   uuid NOT NULL DEFAULT app_current_tenant() REFERENCES tenants (id),
    job_id      uuid NOT NULL DEFAULT app_current_job(),
    client_id   text NOT NULL CHECK (char_length(client_id) <= 2048),
    user_id     text NOT NULL CHECK (btrim(user_id) <> '' AND char_length(user_id) <= 256),
    sid         text NOT NULL CHECK (char_length(sid) <= 256),
    task        text NOT NULL CHECK (char_length(btrim(task)) BETWEEN 1 AND 200),
    description text NOT NULL CHECK (char_length(btrim(description)) BETWEEN 1 AND 2000),
    created_at  timestamptz NOT NULL DEFAULT now()
);
CREATE INDEX IF NOT EXISTS poppy_feedback_recent ON poppy_feedback (tenant_id, job_id, created_at DESC);
ALTER TABLE poppy_feedback ENABLE ROW LEVEL SECURITY;
DROP POLICY IF EXISTS tenant_isolation ON poppy_feedback;
CREATE POLICY tenant_isolation ON poppy_feedback FOR ALL
    USING (tenant_id = app_current_tenant()) WITH CHECK (tenant_id = app_current_tenant());
DROP POLICY IF EXISTS job_scope ON poppy_feedback;
CREATE POLICY job_scope ON poppy_feedback AS RESTRICTIVE FOR ALL
    USING (app_current_job() IS NULL OR job_id = app_current_job())
    WITH CHECK (app_current_job() IS NULL OR job_id = app_current_job());
GRANT SELECT, INSERT ON poppy_feedback TO agent_app;
GRANT SELECT ON poppy_feedback TO agent_runtime;

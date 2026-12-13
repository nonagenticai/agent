-- 0271 — Poppy 1.0 conversations (spec §8) in `agent`: the conversation's Poppy identity and
-- ownership, the event log every read replays, and the per-User request idempotency records.
--
-- A Poppy conversation IS a `conversation` row (channel `api`, `prod` env): its turns are the
-- platform's turns, answered by the runtime. What Poppy adds lives here. Events draw one identity
-- `seq`, so `evt_<seq>` is a total order and a cursor within the conversation. Agent turns are
-- recorded as a company message in this log in addition to the conversation's own delivered row.

CREATE TABLE IF NOT EXISTS poppy_conversation (
    tenant_id             uuid NOT NULL DEFAULT app_current_tenant() REFERENCES tenants (id),
    job_id                uuid NOT NULL DEFAULT app_current_job(),
    conversation_id       text NOT NULL CHECK (char_length(conversation_id) <= 200),
    client_id             text NOT NULL CHECK (char_length(client_id) <= 2048),
    user_id               text NOT NULL CHECK (btrim(user_id) <> '' AND char_length(user_id) <= 256),
    closed_at             timestamptz,
    parent_conversation_id text CHECK (parent_conversation_id IS NULL OR char_length(parent_conversation_id) <= 200),
    requested_event_id    text CHECK (requested_event_id IS NULL OR char_length(requested_event_id) <= 64),
    created_at            timestamptz NOT NULL DEFAULT now(),
    PRIMARY KEY (tenant_id, job_id, conversation_id),
    CONSTRAINT poppy_conversation_conversation FOREIGN KEY (tenant_id, job_id, conversation_id)
        REFERENCES conversation (tenant_id, job_id, conversation_id) ON DELETE CASCADE
);
CREATE INDEX IF NOT EXISTS poppy_conversation_owner
    ON poppy_conversation (tenant_id, job_id, client_id, user_id, created_at DESC);
ALTER TABLE poppy_conversation ENABLE ROW LEVEL SECURITY;
DROP POLICY IF EXISTS tenant_isolation ON poppy_conversation;
CREATE POLICY tenant_isolation ON poppy_conversation FOR ALL
    USING (tenant_id = app_current_tenant()) WITH CHECK (tenant_id = app_current_tenant());
DROP POLICY IF EXISTS job_scope ON poppy_conversation;
CREATE POLICY job_scope ON poppy_conversation AS RESTRICTIVE FOR ALL
    USING (app_current_job() IS NULL OR job_id = app_current_job())
    WITH CHECK (app_current_job() IS NULL OR job_id = app_current_job());
GRANT SELECT, INSERT, UPDATE, DELETE ON poppy_conversation TO agent_app;
GRANT SELECT, INSERT, UPDATE, DELETE ON poppy_conversation TO agent_runtime;

CREATE TABLE IF NOT EXISTS poppy_event (
    seq             bigint GENERATED ALWAYS AS IDENTITY PRIMARY KEY,
    tenant_id       uuid NOT NULL DEFAULT app_current_tenant() REFERENCES tenants (id),
    job_id          uuid NOT NULL DEFAULT app_current_job(),
    conversation_id text NOT NULL,
    kind            text NOT NULL CHECK (kind IN ('message', 'state', 'direct_opened', 'direct_closed')),
    body            jsonb NOT NULL CHECK (jsonb_typeof(body) = 'object'),
    created_at      timestamptz NOT NULL DEFAULT now(),
    CONSTRAINT poppy_event_conversation FOREIGN KEY (tenant_id, job_id, conversation_id)
        REFERENCES poppy_conversation (tenant_id, job_id, conversation_id) ON DELETE CASCADE
);
CREATE INDEX IF NOT EXISTS poppy_event_stream
    ON poppy_event (tenant_id, job_id, conversation_id, seq);
ALTER TABLE poppy_event ENABLE ROW LEVEL SECURITY;
DROP POLICY IF EXISTS tenant_isolation ON poppy_event;
CREATE POLICY tenant_isolation ON poppy_event FOR ALL
    USING (tenant_id = app_current_tenant()) WITH CHECK (tenant_id = app_current_tenant());
DROP POLICY IF EXISTS job_scope ON poppy_event;
CREATE POLICY job_scope ON poppy_event AS RESTRICTIVE FOR ALL
    USING (app_current_job() IS NULL OR job_id = app_current_job())
    WITH CHECK (app_current_job() IS NULL OR job_id = app_current_job());
GRANT SELECT, INSERT, UPDATE, DELETE ON poppy_event TO agent_app;
GRANT SELECT, INSERT, UPDATE, DELETE ON poppy_event TO agent_runtime;

CREATE TABLE IF NOT EXISTS poppy_request (
    tenant_id       uuid NOT NULL DEFAULT app_current_tenant() REFERENCES tenants (id),
    job_id          uuid NOT NULL DEFAULT app_current_job(),
    client_id       text NOT NULL,
    user_id         text NOT NULL,
    request_id      text NOT NULL CHECK (char_length(request_id) BETWEEN 1 AND 256),
    path            text NOT NULL,
    content_hash    text NOT NULL,
    status          integer NOT NULL,
    body            jsonb NOT NULL CHECK (jsonb_typeof(body) = 'object'),
    conversation_id text NOT NULL,
    created_at      timestamptz NOT NULL DEFAULT now(),
    PRIMARY KEY (tenant_id, job_id, client_id, user_id, request_id)
);
ALTER TABLE poppy_request ENABLE ROW LEVEL SECURITY;
DROP POLICY IF EXISTS tenant_isolation ON poppy_request;
CREATE POLICY tenant_isolation ON poppy_request FOR ALL
    USING (tenant_id = app_current_tenant()) WITH CHECK (tenant_id = app_current_tenant());
DROP POLICY IF EXISTS job_scope ON poppy_request;
CREATE POLICY job_scope ON poppy_request AS RESTRICTIVE FOR ALL
    USING (app_current_job() IS NULL OR job_id = app_current_job())
    WITH CHECK (app_current_job() IS NULL OR job_id = app_current_job());
GRANT SELECT, INSERT, UPDATE, DELETE ON poppy_request TO agent_app;
GRANT SELECT, INSERT, UPDATE, DELETE ON poppy_request TO agent_runtime;

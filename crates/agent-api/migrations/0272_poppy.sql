-- 0272 — Poppy 1.0 identity (web presence): the client-document cache, the per-client tenant/job
-- mapping, the client-assertion replay cache and the Session records.
--
-- `poppy_clients` and `poppy_jti` are platform-level: a client document is public, and a jti is
-- attacker-supplied, so neither belongs to a tenant. The mapping and the Session rows do. The
-- mapping is the ONE place a Poppy client is bound to an agent tenant + job; it is seeded
-- operationally and has no default, so an unmapped client is refused at session exchange rather
-- than falling into some tenant's data.

CREATE TABLE IF NOT EXISTS poppy_clients (
    client_id         text PRIMARY KEY
        CHECK (client_id LIKE 'https://%' AND char_length(client_id) <= 2048),
    client_name       text,
    metadata          jsonb NOT NULL CHECK (jsonb_typeof(metadata) = 'object'),
    jwks              jsonb NOT NULL CHECK (jsonb_typeof(jwks) = 'array'),
    fetched_at        timestamptz NOT NULL DEFAULT now(),
    expires_at        timestamptz NOT NULL,
    jwks_refetched_at timestamptz
);
GRANT SELECT, INSERT, UPDATE, DELETE ON poppy_clients TO agent_app;
GRANT SELECT, INSERT, UPDATE, DELETE ON poppy_clients TO agent_runtime;
GRANT SELECT ON poppy_clients TO agent_platform;

-- The per-client tenant + job (owner decision 2026-12-13: one Poppy client, one tenant + job).
-- Platform data: read with no tenant context, written by an operator, never by a request.
CREATE TABLE IF NOT EXISTS poppy_client_tenants (
    client_id  text PRIMARY KEY,
    tenant_id  uuid NOT NULL REFERENCES tenants (id),
    job_id     uuid NOT NULL,
    created_at timestamptz NOT NULL DEFAULT now(),
    CONSTRAINT poppy_client_tenants_job FOREIGN KEY (tenant_id, job_id) REFERENCES jobs (tenant_id, id)
);
GRANT SELECT ON poppy_client_tenants TO agent_app;
GRANT SELECT ON poppy_client_tenants TO agent_runtime;
GRANT SELECT ON poppy_client_tenants TO agent_platform;

-- Client-assertion replay refusal (RFC 7523 jti): one row per consumed jti, purged once expired.
-- A Session's own jti is required by the spec but is not consumed (chat-bridge parity, 2026-12-13).
CREATE TABLE IF NOT EXISTS poppy_jti (
    kind       text NOT NULL CHECK (kind IN ('client_assertion')),
    scope_key  text NOT NULL,
    jti        text NOT NULL,
    expires_at timestamptz NOT NULL,
    PRIMARY KEY (kind, scope_key, jti)
);
GRANT SELECT, INSERT, UPDATE, DELETE ON poppy_jti TO agent_app;
GRANT SELECT, INSERT, DELETE ON poppy_jti TO agent_runtime;
GRANT SELECT ON poppy_jti TO agent_platform;

CREATE TABLE IF NOT EXISTS poppy_sessions (
    id         text PRIMARY KEY CHECK (btrim(id) <> '' AND char_length(id) <= 100),
    tenant_id  uuid NOT NULL DEFAULT app_current_tenant() REFERENCES tenants (id),
    job_id     uuid NOT NULL DEFAULT app_current_job(),
    client_id  text NOT NULL CHECK (char_length(client_id) <= 2048),
    user_id    text NOT NULL CHECK (btrim(user_id) <> '' AND char_length(user_id) <= 256),
    sid        text NOT NULL CHECK (btrim(sid) <> '' AND char_length(sid) <= 256),
    agent_id   text CHECK (agent_id IS NULL OR (btrim(agent_id) <> '' AND char_length(agent_id) <= 256)),
    created_at timestamptz NOT NULL DEFAULT now(),
    expires_at timestamptz NOT NULL,
    ended_at   timestamptz,
    CONSTRAINT poppy_sessions_client_user_sid UNIQUE (client_id, user_id, sid)
);
ALTER TABLE poppy_sessions ENABLE ROW LEVEL SECURITY;
DROP POLICY IF EXISTS tenant_isolation ON poppy_sessions;
CREATE POLICY tenant_isolation ON poppy_sessions FOR ALL
    USING (tenant_id = app_current_tenant()) WITH CHECK (tenant_id = app_current_tenant());
DROP POLICY IF EXISTS job_scope ON poppy_sessions;
CREATE POLICY job_scope ON poppy_sessions AS RESTRICTIVE FOR ALL
    USING (app_current_job() IS NULL OR job_id = app_current_job())
    WITH CHECK (app_current_job() IS NULL OR job_id = app_current_job());
GRANT SELECT, INSERT, UPDATE, DELETE ON poppy_sessions TO agent_app;
GRANT SELECT, INSERT, UPDATE, DELETE ON poppy_sessions TO agent_runtime;

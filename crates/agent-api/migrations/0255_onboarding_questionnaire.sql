-- 0255 — the tenant onboarding capability questionnaire (spec 17 F-05; owner build 2026-11-30).
--
-- Optional, tenant-scoped, one row per tenant. The answers are the four capability groups (data, process, org,
-- tech) the workspace home card asks for; the card is shown until `completed_at` is set. The row is only ever
-- reached through the tenant scoped transaction (`app_current_tenant()`), so the policy is the same tenant isolation
-- every tenant table carries.
CREATE TABLE onboarding_questionnaire (
    tenant_id    uuid        PRIMARY KEY DEFAULT app_current_tenant() REFERENCES tenants (id) ON DELETE CASCADE,
    answers      jsonb       NOT NULL DEFAULT '{}'::jsonb,
    completed_at timestamptz,
    updated_at   timestamptz NOT NULL DEFAULT now(),
    updated_by   text,
    CONSTRAINT onboarding_answers_object CHECK (jsonb_typeof(answers) = 'object')
);
ALTER TABLE onboarding_questionnaire ENABLE ROW LEVEL SECURITY;
CREATE POLICY tenant_isolation ON onboarding_questionnaire FOR ALL
    USING (tenant_id = app_current_tenant()) WITH CHECK (tenant_id = app_current_tenant());
REVOKE ALL ON onboarding_questionnaire FROM PUBLIC;
REVOKE ALL ON onboarding_questionnaire FROM agent_app, agent_runtime;
GRANT SELECT, INSERT, UPDATE ON onboarding_questionnaire TO agent_app;

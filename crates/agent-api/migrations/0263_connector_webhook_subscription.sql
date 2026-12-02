-- 0263 — connector outbound webhooks: a tenant subscribes a URL to its job's case events and receives signed
-- Standard Webhooks deliveries (crate::connectors::webhooks). The DELIVERY rows are provision_outbox rows
-- (op `connector_webhook`), so retries, backoff, the lease and the dead-letter state are the drainer's, not a
-- second mechanism. This table holds only the subscription and its sealed signing secret.
--
-- The secret is sealed under the tenant DEK like a channel binding's credential (custody::seal_fields, AAD
-- tenant ‖ "connector_webhook" ‖ subscription id). `active` false stops new deliveries; the rows already queued
-- still drain (a subscriber that turns a hook off must not lose the deliveries already promised).
CREATE TABLE connector_webhook_subscription (
    id uuid PRIMARY KEY DEFAULT gen_random_uuid(),
    tenant_id uuid NOT NULL,
    job_id uuid NOT NULL,
    label text NOT NULL,
    url text NOT NULL,
    events text[] NOT NULL,
    secret_ciphertext bytea NOT NULL,
    secret_nonce bytea NOT NULL,
    secret_dek_version int NOT NULL,
    secret_fingerprint text NOT NULL,
    active boolean NOT NULL DEFAULT true,
    created_by text NOT NULL,
    created_at timestamptz NOT NULL DEFAULT now(),
    updated_at timestamptz NOT NULL DEFAULT now(),
    CONSTRAINT connector_webhook_subscription_job FOREIGN KEY (tenant_id, job_id) REFERENCES jobs (tenant_id, id),
    CONSTRAINT connector_webhook_subscription_label CHECK (length(label) BETWEEN 1 AND 200),
    CONSTRAINT connector_webhook_subscription_url CHECK (url LIKE 'https://%'),
    CONSTRAINT connector_webhook_subscription_events CHECK (cardinality(events) > 0)
);

CREATE INDEX connector_webhook_subscription_job_idx
    ON connector_webhook_subscription (tenant_id, job_id, active);

-- RLS as any tenant table: isolation by tenant and the restrictive job scope.
ALTER TABLE connector_webhook_subscription ENABLE ROW LEVEL SECURITY;
DROP POLICY IF EXISTS tenant_isolation ON connector_webhook_subscription;
CREATE POLICY tenant_isolation ON connector_webhook_subscription FOR ALL
    USING (tenant_id = app_current_tenant()) WITH CHECK (tenant_id = app_current_tenant());
DROP POLICY IF EXISTS job_scope ON connector_webhook_subscription;
CREATE POLICY job_scope ON connector_webhook_subscription AS RESTRICTIVE FOR ALL
    USING (app_current_job() IS NULL OR job_id = app_current_job())
    WITH CHECK (app_current_job() IS NULL OR job_id = app_current_job());

REVOKE ALL ON connector_webhook_subscription FROM PUBLIC;
REVOKE ALL ON connector_webhook_subscription FROM agent_app, agent_runtime;
-- The routes manage subscriptions; the runtime only reads them to enqueue a delivery (and the drainer reads the
-- sealed secret as agent_app when it sends).
GRANT SELECT, INSERT, UPDATE, DELETE ON connector_webhook_subscription TO agent_app;
GRANT SELECT ON connector_webhook_subscription TO agent_runtime;

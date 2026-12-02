-- 0262 — authorization-code OAuth connect state (platform class). One row per browser connect attempt: the PKCE
-- verifier sealed under the tenant DEK, single-use and short-lived. The callback arrives unauthenticated, so the
-- tenant is learned from this row; it is reached only as `agent_platform` (no tenant column, no RLS, no `agent_app`
-- grant). Connected tokens are written to the instance's ordinary `connector_credential` by the callback.
-- Forward-only.

CREATE TABLE IF NOT EXISTS connector_oauth_state (
    id                          uuid PRIMARY KEY DEFAULT gen_random_uuid(),
    tenant_id                   uuid NOT NULL,
    instance_id                 text NOT NULL,
    state_hash                  text NOT NULL UNIQUE,
    redirect_uri                text NOT NULL,
    code_verifier_ciphertext    bytea NOT NULL,
    code_verifier_nonce         bytea NOT NULL,
    dek_version                 int NOT NULL,
    code_verifier_fingerprint   text NOT NULL,
    expires_at                  timestamptz NOT NULL,
    consumed_at                 timestamptz,
    created_at                  timestamptz NOT NULL DEFAULT now()
);
REVOKE ALL ON connector_oauth_state FROM agent_app;
GRANT SELECT, INSERT, UPDATE ON connector_oauth_state TO agent_platform;

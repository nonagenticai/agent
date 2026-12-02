-- 0266 — `oauth2_authorization_code` (AuthKind::Oauth2AuthorizationCode, added with the authorization-code
-- connector support) was never added to the `auth_kind` CHECKs. Creating an authorization-code PLATFORM template
-- answered 500 (`connector_template_auth_kind_check`), which the 2026-12-02 final attestation found as RV-OAUTH.
-- The tenant table gains the kind too, so a tenant draft may declare it. Forward-only (pre-prod).
ALTER TABLE connector_template
    DROP CONSTRAINT connector_template_auth_kind_check;
ALTER TABLE connector_template
    ADD CONSTRAINT connector_template_auth_kind_check CHECK (auth_kind IN
        ('none', 'api_key_header', 'basic', 'bearer_static', 'oauth2_client_credentials',
         'oauth2_authorization_code', 'bundle_token', 'licence_bearer', 'mtls'));

ALTER TABLE tenant_connector_template
    DROP CONSTRAINT tenant_connector_template_auth_kind_check;
ALTER TABLE tenant_connector_template
    ADD CONSTRAINT tenant_connector_template_auth_kind_check CHECK (auth_kind IN
        ('none', 'api_key_header', 'basic', 'bearer_static', 'oauth2_client_credentials',
         'oauth2_authorization_code', 'licence_bearer', 'mtls'));

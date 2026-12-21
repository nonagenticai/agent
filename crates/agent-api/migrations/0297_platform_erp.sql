-- 0297 — minimal platform ERP module (owner ruling 2026-12-21: customer-support stays in Frappe/helpdesk,
-- commerce operations are a generic platform capability).
--
-- One row per tenant and env for each commerce record:
--   erp_party              a customer/party (name, email, phone, address, roles)
--   erp_offering           a catalogue offering (sku, price, availability, stock)
--   erp_order              an order (party, status, lines, total, delivery/contact snapshot)
--   erp_delivery           a shipment of an order (carrier, tracking, events, address)
--   erp_delivery_problem   a reported delivery problem (`PRB-…`, created by delivery.report_problem)
--   erp_payment            a charge or refund (`REF-…`) of an order
--   erp_contract           a contract / terms acceptance record (contract_id or order_id)
--   erp_document           a document (invoice etc.) linked to an order/party
--
-- Every table: tenant_id defaults to app_current_tenant() and references tenants(id), env is prod|test (default
-- prod), primary key (tenant_id, env, id), RLS tenant_isolation, SELECT/INSERT/UPDATE/DELETE for agent_app and the
-- runtime role agent_runtime. ids are text because the external ERP keys are text (`ORD-LATE-01`, `RET-01`, …).
-- `agent_tenant_tables()` is redefined so tenant erasure covers all eight tables.

CREATE TABLE IF NOT EXISTS erp_party (
    tenant_id      uuid        NOT NULL DEFAULT app_current_tenant() REFERENCES tenants (id),
    env            text        NOT NULL DEFAULT 'prod' CHECK (env IN ('prod', 'test')),
    id             text        NOT NULL CHECK (btrim(id) <> '' AND char_length(id) <= 200),
    name           text        NOT NULL DEFAULT '' CHECK (char_length(name) <= 300),
    email          text        NOT NULL DEFAULT '' CHECK (char_length(email) <= 320),
    phone          text        NOT NULL DEFAULT '' CHECK (char_length(phone) <= 80),
    postal_address jsonb       CHECK (postal_address IS NULL OR jsonb_typeof(postal_address) IN ('object', 'string')),
    locale         text        NOT NULL DEFAULT '' CHECK (char_length(locale) <= 32),
    roles          text[]      NOT NULL DEFAULT ARRAY['customer']::text[],
    extra          jsonb       NOT NULL DEFAULT '{}'::jsonb CHECK (jsonb_typeof(extra) = 'object'),
    created_at     timestamptz NOT NULL DEFAULT now(),
    updated_at     timestamptz NOT NULL DEFAULT now(),
    PRIMARY KEY (tenant_id, env, id)
);
CREATE INDEX IF NOT EXISTS erp_party_email ON erp_party (tenant_id, env, lower(email));
ALTER TABLE erp_party ENABLE ROW LEVEL SECURITY;
DROP POLICY IF EXISTS tenant_isolation ON erp_party;
CREATE POLICY tenant_isolation ON erp_party FOR ALL
    USING (tenant_id = app_current_tenant()) WITH CHECK (tenant_id = app_current_tenant());
REVOKE ALL ON erp_party FROM PUBLIC;
REVOKE ALL ON erp_party FROM agent_app;
GRANT SELECT, INSERT, UPDATE, DELETE ON erp_party TO agent_app, agent_runtime;

CREATE TABLE IF NOT EXISTS erp_offering (
    tenant_id       uuid        NOT NULL DEFAULT app_current_tenant() REFERENCES tenants (id),
    env             text        NOT NULL DEFAULT 'prod' CHECK (env IN ('prod', 'test')),
    id              text        NOT NULL CHECK (btrim(id) <> '' AND char_length(id) <= 200),
    sku             text        NOT NULL DEFAULT '' CHECK (char_length(sku) <= 200),
    name            text        NOT NULL DEFAULT '' CHECK (char_length(name) <= 300),
    description     text        NOT NULL DEFAULT '' CHECK (char_length(description) <= 4000),
    category        text        NOT NULL DEFAULT '' CHECK (char_length(category) <= 200),
    brand           text        NOT NULL DEFAULT '' CHECK (char_length(brand) <= 200),
    price           jsonb,
    availability    text        NOT NULL DEFAULT '' CHECK (char_length(availability) <= 64),
    stock_level     integer,
    warranty_months integer,
    extra           jsonb       NOT NULL DEFAULT '{}'::jsonb CHECK (jsonb_typeof(extra) = 'object'),
    created_at      timestamptz NOT NULL DEFAULT now(),
    updated_at      timestamptz NOT NULL DEFAULT now(),
    PRIMARY KEY (tenant_id, env, id)
);
ALTER TABLE erp_offering ENABLE ROW LEVEL SECURITY;
DROP POLICY IF EXISTS tenant_isolation ON erp_offering;
CREATE POLICY tenant_isolation ON erp_offering FOR ALL
    USING (tenant_id = app_current_tenant()) WITH CHECK (tenant_id = app_current_tenant());
REVOKE ALL ON erp_offering FROM PUBLIC;
REVOKE ALL ON erp_offering FROM agent_app;
GRANT SELECT, INSERT, UPDATE, DELETE ON erp_offering TO agent_app, agent_runtime;

CREATE TABLE IF NOT EXISTS erp_order (
    tenant_id          uuid        NOT NULL DEFAULT app_current_tenant() REFERENCES tenants (id),
    env                text        NOT NULL DEFAULT 'prod' CHECK (env IN ('prod', 'test')),
    id                 text        NOT NULL CHECK (btrim(id) <> '' AND char_length(id) <= 200),
    party_id           text        NOT NULL DEFAULT '' CHECK (char_length(party_id) <= 200),
    status             text        NOT NULL DEFAULT 'processing' CHECK (btrim(status) <> '' AND char_length(status) <= 64),
    placed_at          text        NOT NULL DEFAULT '' CHECK (char_length(placed_at) <= 64),
    delivered_at       text        CHECK (delivered_at IS NULL OR char_length(delivered_at) <= 64),
    lines              jsonb       NOT NULL DEFAULT '[]'::jsonb CHECK (jsonb_typeof(lines) = 'array'),
    total              jsonb,
    delivery_type      text        NOT NULL DEFAULT 'delivery' CHECK (char_length(delivery_type) <= 64),
    payment_method_ref text        NOT NULL DEFAULT '' CHECK (char_length(payment_method_ref) <= 200),
    delivery_address   jsonb       CHECK (delivery_address IS NULL OR jsonb_typeof(delivery_address) IN ('object', 'string')),
    email              text        NOT NULL DEFAULT '' CHECK (char_length(email) <= 320),
    postcode           text        NOT NULL DEFAULT '' CHECK (char_length(postcode) <= 32),
    extra              jsonb       NOT NULL DEFAULT '{}'::jsonb CHECK (jsonb_typeof(extra) = 'object'),
    created_at         timestamptz NOT NULL DEFAULT now(),
    updated_at         timestamptz NOT NULL DEFAULT now(),
    PRIMARY KEY (tenant_id, env, id)
);
CREATE INDEX IF NOT EXISTS erp_order_party ON erp_order (tenant_id, env, party_id);
ALTER TABLE erp_order ENABLE ROW LEVEL SECURITY;
DROP POLICY IF EXISTS tenant_isolation ON erp_order;
CREATE POLICY tenant_isolation ON erp_order FOR ALL
    USING (tenant_id = app_current_tenant()) WITH CHECK (tenant_id = app_current_tenant());
REVOKE ALL ON erp_order FROM PUBLIC;
REVOKE ALL ON erp_order FROM agent_app;
GRANT SELECT, INSERT, UPDATE, DELETE ON erp_order TO agent_app, agent_runtime;

CREATE TABLE IF NOT EXISTS erp_delivery (
    tenant_id       uuid        NOT NULL DEFAULT app_current_tenant() REFERENCES tenants (id),
    env             text        NOT NULL DEFAULT 'prod' CHECK (env IN ('prod', 'test')),
    id              text        NOT NULL CHECK (btrim(id) <> '' AND char_length(id) <= 200),
    order_id        text        NOT NULL DEFAULT '' CHECK (char_length(order_id) <= 200),
    status          text        NOT NULL DEFAULT 'created' CHECK (btrim(status) <> '' AND char_length(status) <= 64),
    carrier         text        NOT NULL DEFAULT '' CHECK (char_length(carrier) <= 200),
    tracking_ref    text        NOT NULL DEFAULT '' CHECK (char_length(tracking_ref) <= 200),
    tracking_url    text        NOT NULL DEFAULT '' CHECK (char_length(tracking_url) <= 2000),
    expected_window jsonb       CHECK (expected_window IS NULL OR jsonb_typeof(expected_window) IN ('object', 'string')),
    address         jsonb       CHECK (address IS NULL OR jsonb_typeof(address) IN ('object', 'string')),
    events          jsonb       NOT NULL DEFAULT '[]'::jsonb CHECK (jsonb_typeof(events) = 'array'),
    delivered_at    text        CHECK (delivered_at IS NULL OR char_length(delivered_at) <= 64),
    redirected_at   text        CHECK (redirected_at IS NULL OR char_length(redirected_at) <= 64),
    extra           jsonb       NOT NULL DEFAULT '{}'::jsonb CHECK (jsonb_typeof(extra) = 'object'),
    created_at      timestamptz NOT NULL DEFAULT now(),
    updated_at      timestamptz NOT NULL DEFAULT now(),
    PRIMARY KEY (tenant_id, env, id)
);
CREATE INDEX IF NOT EXISTS erp_delivery_order ON erp_delivery (tenant_id, env, order_id);
CREATE INDEX IF NOT EXISTS erp_delivery_tracking ON erp_delivery (tenant_id, env, tracking_ref);
ALTER TABLE erp_delivery ENABLE ROW LEVEL SECURITY;
DROP POLICY IF EXISTS tenant_isolation ON erp_delivery;
CREATE POLICY tenant_isolation ON erp_delivery FOR ALL
    USING (tenant_id = app_current_tenant()) WITH CHECK (tenant_id = app_current_tenant());
REVOKE ALL ON erp_delivery FROM PUBLIC;
REVOKE ALL ON erp_delivery FROM agent_app;
GRANT SELECT, INSERT, UPDATE, DELETE ON erp_delivery TO agent_app, agent_runtime;

CREATE TABLE IF NOT EXISTS erp_delivery_problem (
    tenant_id   uuid        NOT NULL DEFAULT app_current_tenant() REFERENCES tenants (id),
    env         text        NOT NULL DEFAULT 'prod' CHECK (env IN ('prod', 'test')),
    id          text        NOT NULL CHECK (btrim(id) <> '' AND char_length(id) <= 200),
    delivery_id text        NOT NULL DEFAULT '' CHECK (char_length(delivery_id) <= 200),
    order_id    text        NOT NULL DEFAULT '' CHECK (char_length(order_id) <= 200),
    problem     text        NOT NULL DEFAULT '' CHECK (char_length(problem) <= 4000),
    photo_ref   text        NOT NULL DEFAULT '' CHECK (char_length(photo_ref) <= 500),
    status      text        NOT NULL DEFAULT 'reported' CHECK (btrim(status) <> '' AND char_length(status) <= 64),
    extra       jsonb       NOT NULL DEFAULT '{}'::jsonb CHECK (jsonb_typeof(extra) = 'object'),
    created_at  timestamptz NOT NULL DEFAULT now(),
    updated_at  timestamptz NOT NULL DEFAULT now(),
    PRIMARY KEY (tenant_id, env, id)
);
ALTER TABLE erp_delivery_problem ENABLE ROW LEVEL SECURITY;
DROP POLICY IF EXISTS tenant_isolation ON erp_delivery_problem;
CREATE POLICY tenant_isolation ON erp_delivery_problem FOR ALL
    USING (tenant_id = app_current_tenant()) WITH CHECK (tenant_id = app_current_tenant());
REVOKE ALL ON erp_delivery_problem FROM PUBLIC;
REVOKE ALL ON erp_delivery_problem FROM agent_app;
GRANT SELECT, INSERT, UPDATE, DELETE ON erp_delivery_problem TO agent_app, agent_runtime;

CREATE TABLE IF NOT EXISTS erp_payment (
    tenant_id     uuid        NOT NULL DEFAULT app_current_tenant() REFERENCES tenants (id),
    env           text        NOT NULL DEFAULT 'prod' CHECK (env IN ('prod', 'test')),
    id            text        NOT NULL CHECK (btrim(id) <> '' AND char_length(id) <= 200),
    order_id      text        NOT NULL DEFAULT '' CHECK (char_length(order_id) <= 200),
    party_id      text        NOT NULL DEFAULT '' CHECK (char_length(party_id) <= 200),
    direction     text        NOT NULL DEFAULT 'charge' CHECK (direction IN ('charge', 'refund')),
    amount        jsonb,
    method_ref    text        NOT NULL DEFAULT '' CHECK (char_length(method_ref) <= 200),
    status        text        NOT NULL DEFAULT 'captured' CHECK (btrim(status) <> '' AND char_length(status) <= 64),
    date          text        NOT NULL DEFAULT '' CHECK (char_length(date) <= 64),
    expected_at   text        CHECK (expected_at IS NULL OR char_length(expected_at) <= 64),
    refund_reason text        NOT NULL DEFAULT '' CHECK (char_length(refund_reason) <= 4000),
    refund_of     text        CHECK (refund_of IS NULL OR char_length(refund_of) <= 200),
    email         text        NOT NULL DEFAULT '' CHECK (char_length(email) <= 320),
    postcode      text        NOT NULL DEFAULT '' CHECK (char_length(postcode) <= 32),
    extra         jsonb       NOT NULL DEFAULT '{}'::jsonb CHECK (jsonb_typeof(extra) = 'object'),
    created_at    timestamptz NOT NULL DEFAULT now(),
    updated_at    timestamptz NOT NULL DEFAULT now(),
    PRIMARY KEY (tenant_id, env, id)
);
CREATE INDEX IF NOT EXISTS erp_payment_order ON erp_payment (tenant_id, env, order_id);
CREATE INDEX IF NOT EXISTS erp_payment_party ON erp_payment (tenant_id, env, party_id);
ALTER TABLE erp_payment ENABLE ROW LEVEL SECURITY;
DROP POLICY IF EXISTS tenant_isolation ON erp_payment;
CREATE POLICY tenant_isolation ON erp_payment FOR ALL
    USING (tenant_id = app_current_tenant()) WITH CHECK (tenant_id = app_current_tenant());
REVOKE ALL ON erp_payment FROM PUBLIC;
REVOKE ALL ON erp_payment FROM agent_app;
GRANT SELECT, INSERT, UPDATE, DELETE ON erp_payment TO agent_app, agent_runtime;

CREATE TABLE IF NOT EXISTS erp_contract (
    tenant_id     uuid        NOT NULL DEFAULT app_current_tenant() REFERENCES tenants (id),
    env           text        NOT NULL DEFAULT 'prod' CHECK (env IN ('prod', 'test')),
    id            text        NOT NULL CHECK (btrim(id) <> '' AND char_length(id) <= 200),
    order_id      text        NOT NULL DEFAULT '' CHECK (char_length(order_id) <= 200),
    party_id      text        NOT NULL DEFAULT '' CHECK (char_length(party_id) <= 200),
    contract_type text        NOT NULL DEFAULT 'terms' CHECK (char_length(contract_type) <= 100),
    status        text        NOT NULL DEFAULT 'accepted' CHECK (char_length(status) <= 64),
    terms_version text        NOT NULL DEFAULT '' CHECK (char_length(terms_version) <= 100),
    accepted_at   text        NOT NULL DEFAULT '' CHECK (char_length(accepted_at) <= 64),
    url           text        NOT NULL DEFAULT '' CHECK (char_length(url) <= 2000),
    extra         jsonb       NOT NULL DEFAULT '{}'::jsonb CHECK (jsonb_typeof(extra) = 'object'),
    created_at    timestamptz NOT NULL DEFAULT now(),
    updated_at    timestamptz NOT NULL DEFAULT now(),
    PRIMARY KEY (tenant_id, env, id)
);
CREATE INDEX IF NOT EXISTS erp_contract_order ON erp_contract (tenant_id, env, order_id);
ALTER TABLE erp_contract ENABLE ROW LEVEL SECURITY;
DROP POLICY IF EXISTS tenant_isolation ON erp_contract;
CREATE POLICY tenant_isolation ON erp_contract FOR ALL
    USING (tenant_id = app_current_tenant()) WITH CHECK (tenant_id = app_current_tenant());
REVOKE ALL ON erp_contract FROM PUBLIC;
REVOKE ALL ON erp_contract FROM agent_app;
GRANT SELECT, INSERT, UPDATE, DELETE ON erp_contract TO agent_app, agent_runtime;

CREATE TABLE IF NOT EXISTS erp_document (
    tenant_id  uuid        NOT NULL DEFAULT app_current_tenant() REFERENCES tenants (id),
    env        text        NOT NULL DEFAULT 'prod' CHECK (env IN ('prod', 'test')),
    id         text        NOT NULL CHECK (btrim(id) <> '' AND char_length(id) <= 200),
    order_id   text        NOT NULL DEFAULT '' CHECK (char_length(order_id) <= 200),
    party_id   text        NOT NULL DEFAULT '' CHECK (char_length(party_id) <= 200),
    kind       text        NOT NULL DEFAULT 'invoice' CHECK (char_length(kind) <= 100),
    issue_date text        NOT NULL DEFAULT '' CHECK (char_length(issue_date) <= 64),
    url        text        NOT NULL DEFAULT '' CHECK (char_length(url) <= 2000),
    extra      jsonb       NOT NULL DEFAULT '{}'::jsonb CHECK (jsonb_typeof(extra) = 'object'),
    created_at timestamptz NOT NULL DEFAULT now(),
    updated_at timestamptz NOT NULL DEFAULT now(),
    PRIMARY KEY (tenant_id, env, id)
);
CREATE INDEX IF NOT EXISTS erp_document_order ON erp_document (tenant_id, env, order_id);
ALTER TABLE erp_document ENABLE ROW LEVEL SECURITY;
DROP POLICY IF EXISTS tenant_isolation ON erp_document;
CREATE POLICY tenant_isolation ON erp_document FOR ALL
    USING (tenant_id = app_current_tenant()) WITH CHECK (tenant_id = app_current_tenant());
REVOKE ALL ON erp_document FROM PUBLIC;
REVOKE ALL ON erp_document FROM agent_app;
GRANT SELECT, INSERT, UPDATE, DELETE ON erp_document TO agent_app, agent_runtime;

-- Tenant erasure covers every table that carries tenant_id (tests/tenant_erase.rs).
CREATE OR REPLACE FUNCTION agent_tenant_tables() RETURNS text[]
LANGUAGE sql IMMUTABLE
SET search_path = public, pg_temp
AS $$
    SELECT ARRAY[
    'release_cut',
    'agent_case_seq', 'agent_handover_events', 'agent_handover_feedback', 'agent_handover_items_owned',
    'agent_handover_seq', 'answer_feedback', 'answer_grounding', 'audit_event', 'business_rule',
    'business_rule_history', 'case_csat', 'case_event', 'channel_conversation_refs',
    'channel_webhook_status', 'connector_contract_result', 'connector_credential', 'connector_sample',
    'connector_oauth_state', 'connector_webhook_subscription',
    'conversation_attachment', 'conversation_attachment_tombstone', 'conversation_attachment_upload_intent',
    'conversation_control', 'conversation_state', 'discovery_cluster', 'discovery_decision',
    'discovery_observation', 'discovery_row', 'discovery_weight', 'draft_ledger', 'draft_test_run',
    'erp_party', 'erp_offering', 'erp_order', 'erp_delivery', 'erp_delivery_problem', 'erp_payment',
    'erp_contract', 'erp_document',
    'field_mapping_override', 'gate_answer', 'generator_cost_line', 'generator_item', 'generator_stage',
    'generator_step', 'handover_policy', 'interaction_deliveries', 'job_agent_role_setting', 'job_api_keys',
    'job_embedding_pin', 'job_gate_option_refinement', 'job_gate_question', 'job_gate_question_setting',
    'job_gate_rule_refinement', 'job_iam_attachment', 'job_knowledge_kind', 'job_operation',
    'job_overlay_row', 'job_routing', 'job_setting_override', 'job_staff', 'job_target',
    'job_target_history', 'job_tool_policy', 'knowledge_upload', 'licence_reissue', 'licence_revocation',
    'licence_work_backoff', 'llm_provider', 'llm_use_binding', 'mcp_task_answers', 'member_invites',
    'member_session', 'member_view_as', 'metering_outbox', 'model_change_job',
    'onboarding_questionnaire', 'ontology_entity', 'ontology_entity_refinement', 'ontology_relation',
    'operation_call_check', 'operation_route', 'party_identity', 'platform_pack', 'platform_pack_leaf',
    'procedure_history', 'procedure_version', 'provider_slot', 'provider_slot_remote', 'provision_outbox',
    'provision_state', 'published_change', 'release_baseline', 'release_bundled_draft', 'release_conflict',
    'release_pack_leaf', 'release_rollback', 'release_snapshot', 'shadow_mode', 'source_run',
    'store_generation', 'subject_state', 'super_admin_active', 'super_admin_view_as', 'support_canned_reply',
    'support_routing', 'support_routing_member', 'template_upgrade_request', 'tenant_app_licence',
    'tenant_calendar', 'tenant_connector_template_op', 'tenant_data_key', 'tenant_licence_verdict',
    'tenant_mcp_binding', 'tenant_offboard', 'test_case', 'toolset_narrowing', 'usage_daily',
    'usage_rollup_daily', 'validation_cut_run', 'validation_grid_run', 'validation_result',
    'web_chat_session', 'agent_handover_items', 'conversation_message', 'discovery_import',
    'gate_evaluation', 'generator_run', 'iam_procedure', 'mcp_tasks', 'users', 'usage_event', 'model_change',
    'operation_call', 'connector_instance', 'provider_slot_secret', 'source', 'tenant_connector_template',
    'validation_question', 'connector_bindings', 'conversation', 'agent_case', 'knowledge_store',
    'authoring_turn', 'authoring_question', 'authoring_artifact', 'authoring_proposal',
    'authoring_session', 'authoring_recommendation',
    'job_release', 'party', 'jobs',
    'conversation_surface', 'poppy_client_tenants', 'poppy_conversation', 'poppy_event', 'poppy_feedback',
    'poppy_request', 'poppy_sessions',
    'conversation_export_target', 'conversation_export_outbox'
    ]
$$;
REVOKE ALL ON FUNCTION agent_tenant_tables() FROM PUBLIC;
GRANT EXECUTE ON FUNCTION agent_tenant_tables() TO agent_platform;

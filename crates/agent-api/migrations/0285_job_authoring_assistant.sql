-- 0285 — Job Authoring Assistant (docs/plans/job-authoring-assistant/DESIGN.md).
--
-- Tenant-admin authoring chat: sessions, turns, open doubts (questions), chat artifacts,
-- proposals and read-only portfolio recommendations. All tenant-scoped (Class Tenant):
-- RLS `tenant_isolation` on every table, full grants to `agent_app`.
--
-- Invariant: the assistant writes ONLY these tables. Job configuration changes happen on
-- accept through the ordinary D54 handlers (`design::track`), never here.
--
-- `usage_event_source_check` gains `'authoring'` (metering source for authoring turns;
-- crate::usage::emit::SOURCES carries the same list).
--
-- `agent_tenant_tables()` is redefined with the six new tables so tenant erasure covers them.

CREATE TABLE IF NOT EXISTS authoring_session (
    id              uuid PRIMARY KEY DEFAULT uuidv7(),
    tenant_id       uuid NOT NULL DEFAULT app_current_tenant() REFERENCES tenants (id),
    created_by      text NOT NULL CHECK (btrim(created_by) <> '' AND char_length(created_by) <= 256),
    title           text NOT NULL DEFAULT '' CHECK (char_length(title) <= 200),
    scope           text NOT NULL DEFAULT 'create' CHECK (scope IN ('create', 'review')),
    leaf_store_id   uuid,
    provider        jsonb CHECK (provider IS NULL OR jsonb_typeof(provider) = 'object'),
    created_at      timestamptz NOT NULL DEFAULT now(),
    updated_at      timestamptz NOT NULL DEFAULT now(),
    CONSTRAINT authoring_session_tenant_id_key UNIQUE (tenant_id, id)
);
CREATE INDEX IF NOT EXISTS authoring_session_recent
    ON authoring_session (tenant_id, created_at DESC);
ALTER TABLE authoring_session ENABLE ROW LEVEL SECURITY;
DROP POLICY IF EXISTS tenant_isolation ON authoring_session;
CREATE POLICY tenant_isolation ON authoring_session FOR ALL
    USING (tenant_id = app_current_tenant()) WITH CHECK (tenant_id = app_current_tenant());
REVOKE ALL ON authoring_session FROM agent_app;
GRANT SELECT, INSERT, UPDATE, DELETE ON authoring_session TO agent_app;

CREATE TABLE IF NOT EXISTS authoring_turn (
    id              uuid PRIMARY KEY DEFAULT uuidv7(),
    tenant_id       uuid NOT NULL DEFAULT app_current_tenant() REFERENCES tenants (id),
    session_id      uuid NOT NULL,
    ord             integer NOT NULL CHECK (ord >= 1),
    role            text NOT NULL CHECK (role IN ('admin', 'assistant')),
    text            text NOT NULL DEFAULT '' CHECK (char_length(text) <= 20000),
    attachments     uuid[] NOT NULL DEFAULT '{}',
    tool_calls      jsonb NOT NULL DEFAULT '[]' CHECK (jsonb_typeof(tool_calls) = 'array'),
    tokens_in       integer NOT NULL DEFAULT 0 CHECK (tokens_in >= 0),
    tokens_out      integer NOT NULL DEFAULT 0 CHECK (tokens_out >= 0),
    provider        text,
    model           text,
    funding         text,
    created_at      timestamptz NOT NULL DEFAULT now(),
    CONSTRAINT authoring_turn_session FOREIGN KEY (tenant_id, session_id)
        REFERENCES authoring_session (tenant_id, id) ON DELETE CASCADE,
    CONSTRAINT authoring_turn_ord_key UNIQUE (tenant_id, session_id, ord)
);
CREATE INDEX IF NOT EXISTS authoring_turn_session_idx
    ON authoring_turn (tenant_id, session_id, ord);
ALTER TABLE authoring_turn ENABLE ROW LEVEL SECURITY;
DROP POLICY IF EXISTS tenant_isolation ON authoring_turn;
CREATE POLICY tenant_isolation ON authoring_turn FOR ALL
    USING (tenant_id = app_current_tenant()) WITH CHECK (tenant_id = app_current_tenant());
REVOKE ALL ON authoring_turn FROM agent_app;
GRANT SELECT, INSERT, UPDATE, DELETE ON authoring_turn TO agent_app;

CREATE TABLE IF NOT EXISTS authoring_question (
    id              uuid PRIMARY KEY DEFAULT uuidv7(),
    tenant_id       uuid NOT NULL DEFAULT app_current_tenant() REFERENCES tenants (id),
    session_id      uuid NOT NULL,
    field           text NOT NULL DEFAULT '' CHECK (char_length(field) <= 200),
    prompt          text NOT NULL CHECK (btrim(prompt) <> '' AND char_length(prompt) <= 2000),
    blocking        boolean NOT NULL DEFAULT true,
    state           text NOT NULL DEFAULT 'asked' CHECK (state IN ('asked', 'answered', 'waived')),
    answer          text CHECK (answer IS NULL OR char_length(answer) <= 4000),
    answered_by     text,
    answered_at     timestamptz,
    created_at      timestamptz NOT NULL DEFAULT now(),
    CONSTRAINT authoring_question_session FOREIGN KEY (tenant_id, session_id)
        REFERENCES authoring_session (tenant_id, id) ON DELETE CASCADE
);
CREATE INDEX IF NOT EXISTS authoring_question_session_idx
    ON authoring_question (tenant_id, session_id, created_at);
ALTER TABLE authoring_question ENABLE ROW LEVEL SECURITY;
DROP POLICY IF EXISTS tenant_isolation ON authoring_question;
CREATE POLICY tenant_isolation ON authoring_question FOR ALL
    USING (tenant_id = app_current_tenant()) WITH CHECK (tenant_id = app_current_tenant());
REVOKE ALL ON authoring_question FROM agent_app;
GRANT SELECT, INSERT, UPDATE, DELETE ON authoring_question TO agent_app;

CREATE TABLE IF NOT EXISTS authoring_artifact (
    id                    uuid PRIMARY KEY DEFAULT uuidv7(),
    tenant_id             uuid NOT NULL DEFAULT app_current_tenant() REFERENCES tenants (id),
    session_id            uuid NOT NULL,
    file_name             text NOT NULL CHECK (char_length(file_name) BETWEEN 1 AND 255),
    ext                   text NOT NULL CHECK (char_length(ext) BETWEEN 1 AND 16),
    bytes                 bigint NOT NULL DEFAULT 0 CHECK (bytes >= 0),
    content_type          text,
    state                 text NOT NULL CHECK (state IN ('ingesting', 'stored', 'queued', 'failed')),
    strata_ingest_job_id  uuid,
    leaf_store_id         uuid,
    document_ids          uuid[] NOT NULL DEFAULT '{}',
    topic_keys            text[] NOT NULL DEFAULT '{}',
    passages              jsonb NOT NULL DEFAULT '[]' CHECK (jsonb_typeof(passages) = 'array'),
    error                 text,
    created_at            timestamptz NOT NULL DEFAULT now(),
    updated_at            timestamptz NOT NULL DEFAULT now(),
    CONSTRAINT authoring_artifact_session FOREIGN KEY (tenant_id, session_id)
        REFERENCES authoring_session (tenant_id, id) ON DELETE CASCADE
);
CREATE INDEX IF NOT EXISTS authoring_artifact_session_idx
    ON authoring_artifact (tenant_id, session_id, created_at);
ALTER TABLE authoring_artifact ENABLE ROW LEVEL SECURITY;
DROP POLICY IF EXISTS tenant_isolation ON authoring_artifact;
CREATE POLICY tenant_isolation ON authoring_artifact FOR ALL
    USING (tenant_id = app_current_tenant()) WITH CHECK (tenant_id = app_current_tenant());
REVOKE ALL ON authoring_artifact FROM agent_app;
GRANT SELECT, INSERT, UPDATE, DELETE ON authoring_artifact TO agent_app;

CREATE TABLE IF NOT EXISTS authoring_proposal (
    id              uuid PRIMARY KEY DEFAULT uuidv7(),
    tenant_id       uuid NOT NULL DEFAULT app_current_tenant() REFERENCES tenants (id),
    session_id      uuid NOT NULL,
    job_id          uuid,
    kind            text NOT NULL CHECK (kind IN ('create_job', 'selection', 'knowledge_kind', 'journey_draft')),
    area            text NOT NULL DEFAULT '' CHECK (char_length(area) <= 100),
    page            text NOT NULL DEFAULT '' CHECK (char_length(page) <= 100),
    target_kind     text NOT NULL DEFAULT '' CHECK (char_length(target_kind) <= 100),
    payload         jsonb NOT NULL DEFAULT '{}' CHECK (jsonb_typeof(payload) = 'object'),
    state           text NOT NULL DEFAULT 'open' CHECK (state IN ('open', 'accepted', 'dismissed')),
    accepted_by     text,
    accepted_at     timestamptz,
    -- design draft ledger row id (`draft_ledger.id`)
    ledger_id       bigint,
    created_at      timestamptz NOT NULL DEFAULT now(),
    CONSTRAINT authoring_proposal_session FOREIGN KEY (tenant_id, session_id)
        REFERENCES authoring_session (tenant_id, id) ON DELETE CASCADE,
    CONSTRAINT authoring_proposal_job FOREIGN KEY (tenant_id, job_id)
        REFERENCES jobs (tenant_id, id)
);
CREATE INDEX IF NOT EXISTS authoring_proposal_session_idx
    ON authoring_proposal (tenant_id, session_id, created_at);
ALTER TABLE authoring_proposal ENABLE ROW LEVEL SECURITY;
DROP POLICY IF EXISTS tenant_isolation ON authoring_proposal;
CREATE POLICY tenant_isolation ON authoring_proposal FOR ALL
    USING (tenant_id = app_current_tenant()) WITH CHECK (tenant_id = app_current_tenant());
REVOKE ALL ON authoring_proposal FROM agent_app;
GRANT SELECT, INSERT, UPDATE, DELETE ON authoring_proposal TO agent_app;

CREATE TABLE IF NOT EXISTS authoring_recommendation (
    id              uuid PRIMARY KEY DEFAULT uuidv7(),
    tenant_id       uuid NOT NULL DEFAULT app_current_tenant() REFERENCES tenants (id),
    kind            text NOT NULL CHECK (kind IN ('combine', 'split', 'unbound_knowledge', 'low_volume_duplicate')),
    job_ids         uuid[] NOT NULL DEFAULT '{}',
    evidence        jsonb NOT NULL DEFAULT '{}' CHECK (jsonb_typeof(evidence) = 'object'),
    status          text NOT NULL DEFAULT 'open' CHECK (status IN ('open', 'accepted', 'dismissed')),
    created_at      timestamptz NOT NULL DEFAULT now(),
    updated_at      timestamptz NOT NULL DEFAULT now(),
    CONSTRAINT authoring_recommendation_key UNIQUE (tenant_id, kind, job_ids)
);
CREATE INDEX IF NOT EXISTS authoring_recommendation_recent
    ON authoring_recommendation (tenant_id, created_at DESC);
ALTER TABLE authoring_recommendation ENABLE ROW LEVEL SECURITY;
DROP POLICY IF EXISTS tenant_isolation ON authoring_recommendation;
CREATE POLICY tenant_isolation ON authoring_recommendation FOR ALL
    USING (tenant_id = app_current_tenant()) WITH CHECK (tenant_id = app_current_tenant());
REVOKE ALL ON authoring_recommendation FROM agent_app;
GRANT SELECT, INSERT, UPDATE, DELETE ON authoring_recommendation TO agent_app;

-- Metering source for authoring turns (usage_event.source).
ALTER TABLE usage_event DROP CONSTRAINT IF EXISTS usage_event_source_check;
ALTER TABLE usage_event
    ADD CONSTRAINT usage_event_source_check CHECK (source IN (
        'turn', 'staff_test', 'generator', 'discovery', 'validation', 'gate', 'authoring'));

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

-- 0300 — BYO tenant service registry (tenant-services v1; docs/contracts/tenant-services/v1).
--
-- `tenant_service_endpoint` is the one tenant-owned registration per canonical service key
-- (`llm_small`, `llm_medium`, `llm_large`, `decision_model`, `embedding`, `reranker`, `vlm`, `ocr`,
-- `asr`, `tts`, `image_gen`, `video_gen`, `unlimited_svg`, `jeveration`, `docling`, `strata_rag`,
-- `strata_ingest`). The token is write-only: sealed under the ProviderSecret keyring (`v2:<kid>:…`),
-- never returned. `token_aad` carries the exact AAD scope string the value was sealed with; rows written
-- by the API use `<tenant>:service_token:<id>`, while backfilled rows keep the legacy scope of the old
-- table (`<tenant>:llm_key:<provider id>` or `<tenant>:slot_key:<slot secret id>`) so their sealed bytes
-- stay readable without re-sealing.
--
-- Backfill (expand-only; the old tables are kept and drained in a later contract step):
--   * `llm_use_binding` + `llm_provider`: qualify -> llm_small, generator -> llm_medium,
--     gates -> decision_model, asr -> asr, tts -> tts; provider, format, URL, model and sealed secret
--     are preserved.
--   * `provider_slot` + `provider_slot_secret`: embedding, reranker, llm_medium (chat), ocr, vlm and
--     asr (transcribe) are filled where the LLM backfill did not already write the service.
--   * tenant rows win over slots for shared keys (`llm_medium`, `asr`); the deployment-default slot
--     (`source = 'default'`) is not a tenant registration and is not copied.
--
-- RLS `tenant_isolation`; agent_app S/I/U/D; agent_runtime SELECT (the runtime daemons resolve service
-- endpoints); agent_tenant_tables() is redefined to include the new table for tenant erasure.

CREATE TABLE IF NOT EXISTS tenant_service_endpoint (
    tenant_id       uuid NOT NULL DEFAULT app_current_tenant(),
    service         text NOT NULL,
    id              uuid NOT NULL DEFAULT gen_random_uuid(),
    provider        text,
    api_format      text,
    destination_url text,
    model           text,
    token_sealed    text,
    token_fpr       text,
    token_aad       text,
    settings        jsonb NOT NULL DEFAULT '{}'::jsonb,
    updated_at      timestamptz NOT NULL DEFAULT clock_timestamp(),
    updated_by      text NOT NULL,
    PRIMARY KEY (tenant_id, service)
);
ALTER TABLE tenant_service_endpoint
    DROP CONSTRAINT IF EXISTS tenant_service_endpoint_tenant,
    ADD CONSTRAINT tenant_service_endpoint_tenant FOREIGN KEY (tenant_id) REFERENCES tenants (id),
    DROP CONSTRAINT IF EXISTS tenant_service_endpoint_tenant_id_key,
    ADD CONSTRAINT tenant_service_endpoint_tenant_id_key UNIQUE (tenant_id, id),
    DROP CONSTRAINT IF EXISTS tenant_service_endpoint_service_check,
    ADD CONSTRAINT tenant_service_endpoint_service_check
        CHECK (service IN (
            'llm_small', 'llm_medium', 'llm_large', 'decision_model', 'embedding', 'reranker',
            'vlm', 'ocr', 'asr', 'tts', 'image_gen', 'video_gen', 'unlimited_svg', 'jeveration',
            'docling', 'strata_rag', 'strata_ingest')),
    DROP CONSTRAINT IF EXISTS tenant_service_endpoint_provider_check,
    ADD CONSTRAINT tenant_service_endpoint_provider_check
        CHECK (provider IS NULL OR char_length(provider) BETWEEN 1 AND 120),
    DROP CONSTRAINT IF EXISTS tenant_service_endpoint_format_check,
    ADD CONSTRAINT tenant_service_endpoint_format_check
        CHECK (api_format IS NULL OR char_length(api_format) BETWEEN 1 AND 120),
    DROP CONSTRAINT IF EXISTS tenant_service_endpoint_url_check,
    ADD CONSTRAINT tenant_service_endpoint_url_check
        CHECK (destination_url IS NULL OR char_length(destination_url) BETWEEN 1 AND 2048),
    DROP CONSTRAINT IF EXISTS tenant_service_endpoint_model_check,
    ADD CONSTRAINT tenant_service_endpoint_model_check
        CHECK (model IS NULL OR char_length(model) BETWEEN 1 AND 200),
    DROP CONSTRAINT IF EXISTS tenant_service_endpoint_token_check,
    ADD CONSTRAINT tenant_service_endpoint_token_check
        CHECK (
            (token_sealed IS NULL OR token_sealed LIKE 'v2:%')
            AND (token_sealed IS NULL) = (token_aad IS NULL)
            AND (token_sealed IS NULL) = (token_fpr IS NULL)),
    DROP CONSTRAINT IF EXISTS tenant_service_endpoint_fpr_check,
    ADD CONSTRAINT tenant_service_endpoint_fpr_check
        CHECK (token_fpr IS NULL OR token_fpr ~ '^[0-9a-f]{8}$'),
    DROP CONSTRAINT IF EXISTS tenant_service_endpoint_settings_check,
    ADD CONSTRAINT tenant_service_endpoint_settings_check
        CHECK (jsonb_typeof(settings) = 'object'),
    DROP CONSTRAINT IF EXISTS tenant_service_endpoint_updated_by_check,
    ADD CONSTRAINT tenant_service_endpoint_updated_by_check
        CHECK (btrim(updated_by) <> '');
ALTER TABLE tenant_service_endpoint ENABLE ROW LEVEL SECURITY;
DROP POLICY IF EXISTS tenant_isolation ON tenant_service_endpoint;
CREATE POLICY tenant_isolation ON tenant_service_endpoint FOR ALL
    USING (tenant_id = app_current_tenant()) WITH CHECK (tenant_id = app_current_tenant());
REVOKE ALL ON tenant_service_endpoint FROM PUBLIC, agent_app, agent_runtime;
GRANT SELECT, INSERT, UPDATE, DELETE ON tenant_service_endpoint TO agent_app;
GRANT SELECT ON tenant_service_endpoint TO agent_runtime;

-- Backfill 1: LLM/speech use bindings -> service rows. Binding order maps every use to one service;
-- the legacy provider row keeps its base URL, first/selected model and sealed secret.
INSERT INTO tenant_service_endpoint (
    tenant_id, service, id, provider, api_format, destination_url, model,
    token_sealed, token_fpr, token_aad, settings, updated_at, updated_by)
SELECT
    b.tenant_id,
    CASE b."use"
        WHEN 'qualify' THEN 'llm_small'
        WHEN 'generator' THEN 'llm_medium'
        WHEN 'gates' THEN 'decision_model'
        WHEN 'asr' THEN 'asr'
        WHEN 'tts' THEN 'tts'
    END,
    gen_random_uuid(),
    p.kind,
    CASE
        WHEN b."use" = 'gates' AND p.kind = 'laya' THEN 'systemone_jev'
        WHEN b."use" = 'asr' THEN '/v1/audio/transcriptions'
        WHEN b."use" = 'tts' THEN '/api/tts/synthesize'
        ELSE 'openai_chat'
    END,
    rtrim(p.base_url, '/'),
    COALESCE(NULLIF(b.model, ''), p.models[1]),
    p.secret_sealed,
    p.secret_fpr,
    CASE WHEN p.secret_sealed IS NOT NULL
         THEN b.tenant_id::text || ':llm_key:' || p.id::text
         ELSE NULL END,
    CASE WHEN b."use" = 'tts' AND b.voice IS NOT NULL
         THEN jsonb_build_object('voice', b.voice)
         ELSE '{}'::jsonb END,
    b.updated_at,
    b.updated_by
FROM llm_use_binding b
JOIN llm_provider p ON p.tenant_id = b.tenant_id AND p.id = b.provider_id
WHERE b.provider_id IS NOT NULL
  AND b."use" IN ('qualify', 'generator', 'gates', 'asr', 'tts')
ON CONFLICT (tenant_id, service) DO NOTHING;

-- Backfill 2: provider slots -> their canonical services (only where the use backfill wrote nothing).
INSERT INTO tenant_service_endpoint (
    tenant_id, service, id, provider, api_format, destination_url, model,
    token_sealed, token_fpr, token_aad, settings, updated_at, updated_by)
SELECT
    s.tenant_id,
    CASE s.slot
        WHEN 'embed' THEN 'embedding'
        WHEN 'rerank' THEN 'reranker'
        WHEN 'chat' THEN 'llm_medium'
        WHEN 'ocr' THEN 'ocr'
        WHEN 'vision' THEN 'vlm'
        WHEN 'transcribe' THEN 'asr'
    END,
    gen_random_uuid(),
    s.kind,
    CASE s.slot
        WHEN 'embed' THEN 'openai_embeddings'
        WHEN 'rerank' THEN 'cohere_rerank'
        WHEN 'chat' THEN 'openai_chat'
        WHEN 'ocr' THEN '/v1/ocr'
        WHEN 'vision' THEN 'openai_chat'
        WHEN 'transcribe' THEN '/v1/audio/transcriptions'
    END,
    rtrim(s.base_url, '/'),
    s.model,
    k.key_sealed,
    k.fingerprint,
    CASE WHEN k.id IS NOT NULL
         THEN s.tenant_id::text || ':slot_key:' || k.id::text
         ELSE NULL END,
    CASE WHEN s.slot = 'embed'
         THEN '{"dimensions":1024}'::jsonb
         ELSE '{}'::jsonb END,
    s.updated_at,
    s.updated_by
FROM provider_slot s
LEFT JOIN provider_slot_secret k ON k.tenant_id = s.tenant_id AND k.id = s.secret_id
WHERE s.configured AND s.source = 'tenant'
ON CONFLICT (tenant_id, service) DO NOTHING;

CREATE OR REPLACE FUNCTION agent_tenant_tables() RETURNS text[]
LANGUAGE sql IMMUTABLE
SET search_path = public, pg_temp
AS $$
    SELECT ARRAY[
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
    'release_cut', 'release_pack_leaf', 'release_rollback', 'release_snapshot', 'shadow_mode', 'source_run',
    'store_generation', 'subject_state', 'super_admin_active', 'super_admin_view_as', 'support_canned_reply',
    'support_routing', 'support_routing_member', 'template_upgrade_request', 'tenant_app_licence',
    'tenant_calendar', 'tenant_connector_template_op', 'tenant_data_key', 'tenant_licence_verdict',
    'tenant_mcp_binding', 'tenant_offboard', 'tenant_service_endpoint', 'test_case',
    'toolset_narrowing', 'usage_daily', 'usage_rollup_daily', 'validation_cut_run', 'validation_grid_run',
    'validation_result', 'web_chat_session', 'agent_handover_items', 'conversation_message',
    'discovery_import', 'gate_evaluation', 'generator_run', 'iam_procedure', 'mcp_tasks', 'users',
    'usage_event', 'model_change', 'operation_call', 'connector_instance', 'provider_slot_secret',
    'source', 'tenant_connector_template', 'validation_question', 'connector_bindings', 'conversation',
    'agent_case', 'knowledge_store', 'authoring_turn', 'authoring_question', 'authoring_artifact',
    'authoring_proposal', 'authoring_session', 'authoring_recommendation', 'job_release', 'party', 'jobs',
    'conversation_surface', 'poppy_client_tenants', 'poppy_conversation', 'poppy_event', 'poppy_feedback',
    'poppy_request', 'poppy_sessions', 'conversation_export_target', 'conversation_export_outbox'
    ]
$$;
REVOKE ALL ON FUNCTION agent_tenant_tables() FROM PUBLIC;
GRANT EXECUTE ON FUNCTION agent_tenant_tables() TO agent_platform;

-- 0316 — eval audits (docs/plans/agent-eval-platform.md): the mechanical checklist and grader controls recorded
-- against an instrument version, and the findings a person decides. Forward-only, drift-tolerant (IF NOT EXISTS,
-- DROP … IF EXISTS + ADD, REVOKE ALL + GRANT) as 0315.
--
-- Invariants carried in the schema:
--   * an audit is append-only (`eval_audit`: SELECT, INSERT only for agent_app) — it never edits the instrument,
--     its cases, its metrics or its versions;
--   * a finding starts `open` and a person decides it (`accepted` / `dismissed`), recording who and when.

-- ── eval_audit ───────────────────────────────────────────────────────────────────────────────────
CREATE TABLE IF NOT EXISTS eval_audit (
    id                uuid NOT NULL DEFAULT gen_random_uuid() PRIMARY KEY,
    tenant_id         uuid NOT NULL DEFAULT app_current_tenant(),
    job_id            uuid NOT NULL DEFAULT app_current_job(),
    instrument_id     uuid NOT NULL,
    version_id        uuid NOT NULL,
    instrument_digest text NOT NULL CHECK (instrument_digest ~ '^sha256:[0-9a-f]{64}$'),
    status            text NOT NULL DEFAULT 'complete' CHECK (status IN ('complete')),
    checklist         jsonb NOT NULL DEFAULT '[]'::jsonb CHECK (jsonb_typeof(checklist) = 'array'),
    controls          jsonb NOT NULL DEFAULT '{}'::jsonb CHECK (jsonb_typeof(controls) = 'object'),
    summary           jsonb NOT NULL DEFAULT '{}'::jsonb CHECK (jsonb_typeof(summary) = 'object'),
    created_by        text NOT NULL CHECK (btrim(created_by) <> ''),
    created_at        timestamptz NOT NULL DEFAULT now(),
    CONSTRAINT eval_audit_instrument FOREIGN KEY (instrument_id) REFERENCES eval_instrument (id),
    CONSTRAINT eval_audit_version FOREIGN KEY (version_id) REFERENCES eval_version (id)
);
CREATE INDEX IF NOT EXISTS eval_audit_instrument_idx
    ON eval_audit (tenant_id, job_id, instrument_id, created_at DESC);

-- ── eval_audit_finding ───────────────────────────────────────────────────────────────────────────
CREATE TABLE IF NOT EXISTS eval_audit_finding (
    id            uuid NOT NULL DEFAULT gen_random_uuid() PRIMARY KEY,
    tenant_id     uuid NOT NULL DEFAULT app_current_tenant(),
    job_id        uuid NOT NULL DEFAULT app_current_job(),
    audit_id      uuid NOT NULL,
    instrument_id uuid NOT NULL,
    code          text NOT NULL CHECK (btrim(code) <> '' AND char_length(code) <= 80),
    severity      text NOT NULL CHECK (severity IN ('info', 'warn', 'fail')),
    message       text NOT NULL CHECK (btrim(message) <> '' AND char_length(message) <= 2000),
    detail        jsonb NOT NULL DEFAULT '{}'::jsonb CHECK (jsonb_typeof(detail) = 'object'),
    decision      text NOT NULL DEFAULT 'open' CHECK (decision IN ('open', 'accepted', 'dismissed')),
    decided_by    text,
    decided_at    timestamptz,
    decision_note text CHECK (decision_note IS NULL OR char_length(decision_note) <= 4000),
    created_at    timestamptz NOT NULL DEFAULT now(),
    CONSTRAINT eval_audit_finding_audit FOREIGN KEY (audit_id) REFERENCES eval_audit (id),
    CONSTRAINT eval_audit_finding_instrument FOREIGN KEY (instrument_id) REFERENCES eval_instrument (id),
    CONSTRAINT eval_audit_finding_decided CHECK (
        (decision = 'open' AND decided_by IS NULL AND decided_at IS NULL)
        OR (decision <> 'open' AND decided_by IS NOT NULL AND decided_at IS NOT NULL))
);
CREATE INDEX IF NOT EXISTS eval_audit_finding_audit_idx
    ON eval_audit_finding (tenant_id, job_id, audit_id, created_at);

-- ── RLS + grants (tenant_isolation + restrictive job_scope, as 0315) ──────────────────────────────
DO $$
DECLARE
    t text;
BEGIN
    FOREACH t IN ARRAY ARRAY['eval_audit', 'eval_audit_finding'] LOOP
        EXECUTE format('ALTER TABLE %I ENABLE ROW LEVEL SECURITY', t);
        EXECUTE format('DROP POLICY IF EXISTS tenant_isolation ON %I', t);
        EXECUTE format('CREATE POLICY tenant_isolation ON %I FOR ALL '
                       'USING (tenant_id = app_current_tenant()) WITH CHECK (tenant_id = app_current_tenant())', t);
        EXECUTE format('DROP POLICY IF EXISTS job_scope ON %I', t);
        EXECUTE format('CREATE POLICY job_scope ON %I AS RESTRICTIVE FOR ALL '
                       'USING (app_current_job() IS NULL OR job_id = app_current_job()) '
                       'WITH CHECK (app_current_job() IS NULL OR job_id = app_current_job())', t);
    END LOOP;
END $$;

REVOKE ALL ON eval_audit, eval_audit_finding FROM PUBLIC;
REVOKE ALL ON eval_audit, eval_audit_finding FROM agent_app;
-- The audit record is append-only; a finding's decision columns are updated by the decide route.
GRANT SELECT, INSERT ON eval_audit TO agent_app;
GRANT SELECT, INSERT, UPDATE ON eval_audit_finding TO agent_app;

-- ── tenant erasure covers every table that carries tenant_id (tests/tenant_erase.rs) ──────────────
-- Children before parents (FK order); every eval table before `jobs`, which they reference.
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
    'licence_work_backoff', 'mcp_task_answers', 'member_invites',
    'member_session', 'member_view_as', 'metering_outbox', 'model_change_job',
    'onboarding_questionnaire', 'ontology_entity', 'ontology_entity_refinement', 'ontology_relation',
    'operation_call_check', 'operation_route', 'party_identity', 'platform_pack', 'platform_pack_leaf',
    'procedure_history', 'procedure_version', 'provision_outbox',
    'provision_state', 'published_change', 'release_baseline', 'release_bundled_draft', 'release_conflict',
    'release_cut', 'release_pack_leaf', 'release_rollback', 'release_snapshot', 'shadow_mode', 'source_run',
    'store_generation', 'subject_state', 'super_admin_active', 'super_admin_view_as', 'support_canned_reply',
    'support_routing', 'support_routing_member', 'template_upgrade_request', 'tenant_app_licence',
    'tenant_calendar', 'tenant_connector_template_op', 'tenant_data_key', 'tenant_licence_verdict',
    'tenant_mcp_binding', 'tenant_offboard', 'legacy_unbackfilled_llm_use_recovery', 'legacy_unbackfilled_provider_slot_recovery',
    'tenant_service_endpoint', 'tenant_service_slot_state', 'test_case',
    'toolset_narrowing', 'usage_daily', 'usage_rollup_daily', 'validation_cut_run', 'validation_grid_run',
    'validation_result', 'web_chat_session', 'agent_handover_items', 'conversation_message',
    'conversation_worker_mirror',
    'discovery_import', 'gate_evaluation', 'generator_run', 'iam_procedure', 'mcp_tasks', 'users',
    'eval_audit_finding', 'eval_audit', 'eval_trace', 'eval_case_result', 'eval_attempt_error', 'eval_run',
    'eval_climb', 'eval_signoff', 'eval_metric', 'eval_case', 'eval_version', 'eval_instrument',
    'usage_event', 'model_change', 'operation_call', 'connector_instance',
    'source', 'tenant_connector_template', 'validation_question', 'connector_bindings', 'conversation',
    'agent_case', 'knowledge_store', 'authoring_turn', 'authoring_question', 'authoring_artifact',
    'authoring_proposal', 'authoring_session', 'authoring_recommendation', 'job_release', 'party', 'jobs',
    'conversation_surface', 'poppy_client_tenants', 'poppy_conversation', 'poppy_event', 'poppy_feedback',
    'poppy_request', 'poppy_sessions', 'conversation_export_target', 'conversation_export_outbox'
    ]
$$;
REVOKE ALL ON FUNCTION agent_tenant_tables() FROM PUBLIC;
GRANT EXECUTE ON FUNCTION agent_tenant_tables() TO agent_platform;

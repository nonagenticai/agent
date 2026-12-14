-- 0278 — conversation export to the conveyor transcript store (web presence).
--
-- `conversation_export_target` names the agent (tenant, job) pairs whose conversations are mirrored into a
-- conveyor tenant (`conveyor_tenant_id`). Operator data: no rows by default, so nothing is exported until a
-- job is explicitly mapped. `conversation_export_outbox` is the durable queue: every customer/agent/staff
-- message of a mapped job is queued in the same transaction that stores it, and one worker per replica
-- claims due rows through `agent_claim_conversation_export` (SECURITY DEFINER, the 0206 claim shape) and
-- imports them with `conversations.upsert` + `conversations.import_turns`. An export failure never fails the
-- customer turn; the row stays pending and is retried with backoff.

CREATE SEQUENCE IF NOT EXISTS conversation_export_seq;

CREATE TABLE IF NOT EXISTS conversation_export_target (
    tenant_id          uuid NOT NULL DEFAULT app_current_tenant() REFERENCES tenants (id),
    job_id             uuid NOT NULL,
    conveyor_tenant_id uuid NOT NULL,
    created_at         timestamptz NOT NULL DEFAULT now(),
    PRIMARY KEY (tenant_id, job_id),
    CONSTRAINT conversation_export_target_job FOREIGN KEY (tenant_id, job_id) REFERENCES jobs (tenant_id, id)
);
ALTER TABLE conversation_export_target ENABLE ROW LEVEL SECURITY;
DROP POLICY IF EXISTS tenant_isolation ON conversation_export_target;
CREATE POLICY tenant_isolation ON conversation_export_target FOR ALL
    USING (tenant_id = app_current_tenant()) WITH CHECK (tenant_id = app_current_tenant());
GRANT SELECT ON conversation_export_target TO agent_app;
GRANT SELECT ON conversation_export_target TO agent_runtime;
GRANT SELECT ON conversation_export_target TO agent_platform;

CREATE TABLE IF NOT EXISTS conversation_export_outbox (
    id              bigint GENERATED ALWAYS AS IDENTITY PRIMARY KEY,
    tenant_id       uuid NOT NULL DEFAULT app_current_tenant() REFERENCES tenants (id),
    job_id          uuid NOT NULL,
    conversation_id text NOT NULL,
    message_id      uuid NOT NULL,
    seq             bigint NOT NULL,
    role            text NOT NULL,
    body            text NOT NULL,
    at_ms           bigint NOT NULL,
    state           text NOT NULL DEFAULT 'pending' CHECK (state IN ('pending', 'sent', 'failed')),
    due_at          timestamptz NOT NULL DEFAULT now(),
    claim           uuid,
    attempts        integer NOT NULL DEFAULT 0,
    last_error      text,
    created_at      timestamptz NOT NULL DEFAULT now(),
    sent_at         timestamptz,
    UNIQUE (tenant_id, job_id, conversation_id, message_id),
    CONSTRAINT conversation_export_outbox_job FOREIGN KEY (tenant_id, job_id) REFERENCES jobs (tenant_id, id)
);
CREATE INDEX IF NOT EXISTS conversation_export_outbox_due
    ON conversation_export_outbox (due_at, id) WHERE state = 'pending';
ALTER TABLE conversation_export_outbox ENABLE ROW LEVEL SECURITY;
DROP POLICY IF EXISTS tenant_isolation ON conversation_export_outbox;
CREATE POLICY tenant_isolation ON conversation_export_outbox FOR ALL
    USING (tenant_id = app_current_tenant()) WITH CHECK (tenant_id = app_current_tenant());
DROP POLICY IF EXISTS job_scope ON conversation_export_outbox;
CREATE POLICY job_scope ON conversation_export_outbox AS RESTRICTIVE FOR ALL
    USING (app_current_job() IS NULL OR job_id = app_current_job())
    WITH CHECK (app_current_job() IS NULL OR job_id = app_current_job());
GRANT SELECT, INSERT, UPDATE ON conversation_export_outbox TO agent_app;
GRANT SELECT, INSERT, UPDATE ON conversation_export_outbox TO agent_runtime;
GRANT USAGE ON SEQUENCE conversation_export_seq TO agent_app;
GRANT USAGE ON SEQUENCE conversation_export_seq TO agent_runtime;

CREATE OR REPLACE FUNCTION agent_claim_conversation_export(p_limit integer, p_lease_secs integer)
    RETURNS TABLE (
        tenant_id uuid, job_id uuid, conversation_id text, message_id uuid, seq bigint,
        role text, body text, at_ms bigint, conveyor_tenant_id uuid, claim uuid, attempts integer
    )
    LANGUAGE plpgsql VOLATILE SECURITY DEFINER
    SET search_path = public, pg_temp
    AS $$
#variable_conflict use_column
BEGIN
    IF p_limit IS NULL OR p_limit < 1 OR p_limit > 1000 THEN
        RAISE EXCEPTION 'agent_claim_conversation_export: limit must be 1..1000' USING ERRCODE = '22023';
    END IF;
    IF p_lease_secs IS NULL OR p_lease_secs < 1 OR p_lease_secs > 3600 THEN
        RAISE EXCEPTION 'agent_claim_conversation_export: lease must be 1..3600 s' USING ERRCODE = '22023';
    END IF;
    RETURN QUERY
        WITH due AS (
            SELECT o.id
              FROM conversation_export_outbox o
             WHERE o.state = 'pending' AND o.due_at <= now()
             ORDER BY o.due_at, o.id
             LIMIT p_limit
             FOR UPDATE SKIP LOCKED
        ),
        claimed AS (
            UPDATE conversation_export_outbox o
               SET claim = gen_random_uuid(),
                   due_at = now() + make_interval(secs => p_lease_secs),
                   attempts = o.attempts + 1
              FROM due
             WHERE o.id = due.id
            RETURNING o.tenant_id, o.job_id, o.conversation_id, o.message_id, o.seq, o.role, o.body,
                      o.at_ms, o.claim, o.attempts
        )
        SELECT c.tenant_id, c.job_id, c.conversation_id, c.message_id, c.seq, c.role, c.body,
               c.at_ms, t.conveyor_tenant_id, c.claim, c.attempts
          FROM claimed c
          JOIN conversation_export_target t
            ON t.tenant_id = c.tenant_id AND t.job_id = c.job_id
         ORDER BY c.seq;
END;
$$;

GRANT EXECUTE ON FUNCTION agent_claim_conversation_export(integer, integer) TO agent_app;
GRANT EXECUTE ON FUNCTION agent_claim_conversation_export(integer, integer) TO agent_runtime;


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
    'licence_work_backoff', 'llm_provider', 'llm_use_binding', 'mcp_task_answers', 'member_entitlement',
    'member_invites', 'member_session', 'member_view_as', 'metering_outbox', 'model_change_job',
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
    'job_release', 'party', 'jobs',
    'conversation_surface', 'poppy_client_tenants', 'poppy_conversation', 'poppy_event', 'poppy_feedback',
    'poppy_request', 'poppy_sessions',
    'conversation_export_target', 'conversation_export_outbox'
    ]
$$;
REVOKE ALL ON FUNCTION agent_tenant_tables() FROM PUBLIC;
GRANT EXECUTE ON FUNCTION agent_tenant_tables() TO agent_platform;

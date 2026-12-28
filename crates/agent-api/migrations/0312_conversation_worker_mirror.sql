-- 0312 — Telegram worker topic mirror (issue #275 follow-up): after a handover opened a Telegram forum topic, the
-- visitor's and the assistant's lines are mirrored into it (crate::conversations::worker_mirror). Forward-only
-- (pre-prod), drift-tolerant (IF NOT EXISTS, CREATE OR REPLACE).
--
-- Order: it references only 0061's `conversation_message`/`channel_conversation_refs`, 0063's `agent_handover_items`,
-- 0120's `connector_bindings` and the `agent_app` / `agent_runtime` roles, so it runs after them in every order.
--
-- A `customer` or `agent` message stored while its conversation has an open handover item, on a job with a verified,
-- enabled Telegram worker binding, is queued in the message's own transaction: `state = 'pending'`, `due_at = now()`,
-- `body` = the prefixed, redacted line to post (`💬 …` / `🤖 …`). ONE sweeper loop per replica drains due rows across
-- tenants through `agent_claim_worker_mirror(limit, lease_secs)` (SECURITY DEFINER, the 0206 claim shape): due rows
-- are picked `FOR UPDATE SKIP LOCKED`, leased (`due_at` pushed out), stamped with a fresh `claim` token and counted
-- (`attempts`) in one statement, committed before the edge is called. Every outcome is written back only while the
-- token is still the row's, so two sweepers never post one line twice. States: pending → sent | skipped (the item
-- closed, or no thread opened in time: nothing to mirror to) | failed (refused, or attempts exhausted). The claim
-- function returns ids only — never the text.

CREATE TABLE IF NOT EXISTS conversation_worker_mirror (
    id              bigint GENERATED ALWAYS AS IDENTITY PRIMARY KEY,
    tenant_id       uuid NOT NULL DEFAULT app_current_tenant() REFERENCES tenants (id),
    job_id          uuid NOT NULL,
    conversation_id text NOT NULL,
    message_id      uuid NOT NULL UNIQUE,
    item_id         text NOT NULL,
    role            text NOT NULL CHECK (role IN ('customer', 'agent')),
    body            text NOT NULL,
    at_ms           bigint NOT NULL,
    state           text NOT NULL DEFAULT 'pending' CHECK (state IN ('pending', 'sent', 'skipped', 'failed')),
    due_at          timestamptz DEFAULT now(),
    claim           uuid,
    attempts        integer NOT NULL DEFAULT 0,
    last_error      text,
    created_at      timestamptz NOT NULL DEFAULT now(),
    sent_at         timestamptz,
    CONSTRAINT conversation_worker_mirror_job FOREIGN KEY (tenant_id, job_id) REFERENCES jobs (tenant_id, id),
    CONSTRAINT conversation_worker_mirror_state CHECK (
        (state = 'pending') = (due_at IS NOT NULL)
        AND (state = 'sent') = (sent_at IS NOT NULL)
    )
);
CREATE INDEX IF NOT EXISTS conversation_worker_mirror_due
    ON conversation_worker_mirror (due_at, id) WHERE state = 'pending';
ALTER TABLE conversation_worker_mirror ENABLE ROW LEVEL SECURITY;
DROP POLICY IF EXISTS tenant_isolation ON conversation_worker_mirror;
CREATE POLICY tenant_isolation ON conversation_worker_mirror FOR ALL
    USING (tenant_id = app_current_tenant()) WITH CHECK (tenant_id = app_current_tenant());
DROP POLICY IF EXISTS job_scope ON conversation_worker_mirror;
CREATE POLICY job_scope ON conversation_worker_mirror AS RESTRICTIVE FOR ALL
    USING (app_current_job() IS NULL OR job_id = app_current_job())
    WITH CHECK (app_current_job() IS NULL OR job_id = app_current_job());
-- agent_app: the message path (queue) and the sweeper (claim, update); agent_runtime: the runtime's own turn and
-- reply appends queue a line in the same transaction as the message.
GRANT SELECT, INSERT, UPDATE ON conversation_worker_mirror TO agent_app;
GRANT SELECT, INSERT ON conversation_worker_mirror TO agent_runtime;

CREATE OR REPLACE FUNCTION agent_claim_worker_mirror(p_limit integer, p_lease_secs integer)
    RETURNS TABLE (tenant_id uuid, job_id uuid, conversation_id text, message_id uuid, claim uuid, attempts integer)
    LANGUAGE plpgsql VOLATILE SECURITY DEFINER
    SET search_path = public, pg_temp
    AS $$
#variable_conflict use_column
BEGIN
    IF p_limit IS NULL OR p_limit < 1 OR p_limit > 1000 THEN
        RAISE EXCEPTION 'agent_claim_worker_mirror: limit must be 1..1000' USING ERRCODE = '22023';
    END IF;
    IF p_lease_secs IS NULL OR p_lease_secs < 1 OR p_lease_secs > 3600 THEN
        RAISE EXCEPTION 'agent_claim_worker_mirror: lease must be 1..3600 s' USING ERRCODE = '22023';
    END IF;
    RETURN QUERY
        WITH due AS (
            SELECT m.id AS id
              FROM conversation_worker_mirror m
             WHERE m.state = 'pending' AND m.due_at <= now()
             ORDER BY m.due_at, m.id
             LIMIT p_limit
               FOR UPDATE SKIP LOCKED
        )
        UPDATE conversation_worker_mirror m
           SET due_at = now() + make_interval(secs => p_lease_secs),
               claim = gen_random_uuid(),
               attempts = m.attempts + 1
          FROM due
         WHERE m.id = due.id
        RETURNING m.tenant_id, m.job_id, m.conversation_id, m.message_id, m.claim, m.attempts;
END;
$$;
REVOKE ALL ON FUNCTION agent_claim_worker_mirror(integer, integer) FROM PUBLIC;
GRANT EXECUTE ON FUNCTION agent_claim_worker_mirror(integer, integer) TO agent_app;

-- Tenant erasure covers every table that carries tenant_id (tests/tenant_erase.rs).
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

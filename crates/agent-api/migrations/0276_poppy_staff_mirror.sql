-- 0276 — Poppy sees a person's replies (spec §8.5): a staff message in a Poppy conversation is
-- mirrored into `poppy_event` as a company message authored by a human, so the agent's event log is
-- the whole conversation and keeps one identity `seq` for its cursor. Agent replies are recorded by
-- the turn path itself; only `staff` rows need mirroring.
CREATE OR REPLACE FUNCTION agent_poppy_mirror_staff() RETURNS trigger
    LANGUAGE plpgsql
    AS $$
BEGIN
    IF NEW.role = 'staff'
       AND EXISTS (
           SELECT 1 FROM poppy_conversation c
            WHERE c.tenant_id = NEW.tenant_id
              AND c.job_id = NEW.job_id
              AND c.conversation_id = NEW.conversation_id
       )
    THEN
        INSERT INTO poppy_event (tenant_id, job_id, conversation_id, kind, body)
        VALUES (
            NEW.tenant_id,
            NEW.job_id,
            NEW.conversation_id,
            'message',
            jsonb_build_object('message', jsonb_build_object(
                'id', 'msg_m' || NEW.message_id::text,
                'role', 'company',
                'author', jsonb_build_object('type', 'human'),
                'text', NEW.text
            ))
        );
    END IF;
    RETURN NEW;
END $$;

DROP TRIGGER IF EXISTS poppy_mirror_staff ON conversation_message;
CREATE TRIGGER poppy_mirror_staff
    AFTER INSERT ON conversation_message
    FOR EACH ROW
    EXECUTE FUNCTION agent_poppy_mirror_staff();


-- Web presence tables carrying a tenant_id (0270-0275): the erasure purge covers them too.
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
    'poppy_request', 'poppy_sessions'
    ]
$$;
REVOKE ALL ON FUNCTION agent_tenant_tables() FROM PUBLIC;
GRANT EXECUTE ON FUNCTION agent_tenant_tables() TO agent_platform;

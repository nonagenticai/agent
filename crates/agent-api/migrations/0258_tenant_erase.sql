-- 0258 — tenant erasure (owner decision 2026-12-01). Offboard archives, disables members and revokes licences;
-- this is the separate, explicit erasure of an ARCHIVED tenant's data and identities. A super_admin route
-- (crate::tenants::erase) runs it behind an allowlist, an exact name+id confirmation and a dry-run plan hash. The
-- journal outlives the tenant (no FK), and platform audit rows carry the proof. Forward-only.

CREATE TABLE IF NOT EXISTS tenant_erase (
    id           uuid PRIMARY KEY DEFAULT gen_random_uuid(),
    tenant_id    uuid NOT NULL,
    tenant_name  text NOT NULL,
    plan_hash    text NOT NULL,
    plan         jsonb NOT NULL DEFAULT '{}',
    steps        jsonb NOT NULL DEFAULT '[]',
    status       text NOT NULL CHECK (status IN ('executing', 'done', 'failed')),
    actor_sub    text NOT NULL,
    error        text,
    created_at   timestamptz NOT NULL DEFAULT clock_timestamp(),
    updated_at   timestamptz NOT NULL DEFAULT clock_timestamp()
);
REVOKE ALL ON tenant_erase FROM agent_app;
GRANT SELECT, INSERT, UPDATE ON tenant_erase TO agent_platform;

-- Every table carrying tenant_id, in delete order (children before parents), computed from pg_constraint on the
-- production schema. tests/tenant_erase.rs fails when information_schema has a tenant_id table this list lacks:
-- a later migration that adds one must extend it.
CREATE OR REPLACE FUNCTION agent_tenant_tables() RETURNS text[]
LANGUAGE sql IMMUTABLE
SET search_path = public, pg_temp
AS $$
    SELECT ARRAY[
    'agent_case_seq', 'agent_handover_events', 'agent_handover_feedback', 'agent_handover_items_owned',
    'agent_handover_seq', 'answer_feedback', 'answer_grounding', 'audit_event', 'business_rule',
    'business_rule_history', 'case_csat', 'case_event', 'channel_conversation_refs',
    'channel_webhook_status', 'connector_contract_result', 'connector_credential', 'connector_sample',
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
    'job_release', 'party', 'jobs'
    ]
$$;
REVOKE ALL ON FUNCTION agent_tenant_tables() FROM PUBLIC;
GRANT EXECUTE ON FUNCTION agent_tenant_tables() TO agent_platform;

-- The per-table row counts a dry run reports (only the non-zero tables).
CREATE OR REPLACE FUNCTION agent_tenant_counts(p_tenant uuid) RETURNS jsonb
LANGUAGE plpgsql STABLE SECURITY DEFINER
SET search_path = public, pg_temp
AS $$
DECLARE
    t   text;
    n   bigint;
    out jsonb := '{}'::jsonb;
BEGIN
    FOREACH t IN ARRAY agent_tenant_tables() LOOP
        EXECUTE format('SELECT count(*) FROM %I WHERE tenant_id = $1', t) INTO n USING p_tenant;
        IF n > 0 THEN
            out := out || jsonb_build_object(t, n);
        END IF;
    END LOOP;
    RETURN out;
END
$$;
REVOKE ALL ON FUNCTION agent_tenant_counts(uuid) FROM PUBLIC;
REVOKE ALL ON FUNCTION agent_tenant_counts(uuid) FROM agent_app;
GRANT EXECUTE ON FUNCTION agent_tenant_counts(uuid) TO agent_platform;

-- The purge itself: break the jobs <-> job_release cycle, delete every tenant-scoped row in order, then the tenant.
-- `agent_handover_items_owned` (and any sibling) is a VIEW over a table deleted on its own: only real tables are
-- deleted from (a view cannot be), so the list may carry view names without breaking the purge.
CREATE OR REPLACE FUNCTION agent_tenant_purge(p_tenant uuid) RETURNS void
LANGUAGE plpgsql SECURITY DEFINER
SET search_path = public, pg_temp
AS $$
DECLARE
    t text;
BEGIN
    UPDATE jobs SET current_release_id = NULL WHERE tenant_id = p_tenant;
    FOREACH t IN ARRAY agent_tenant_tables() LOOP
        IF EXISTS (
            SELECT 1 FROM pg_class c JOIN pg_namespace n ON n.oid = c.relnamespace
             WHERE n.nspname = 'public' AND c.relname = t AND c.relkind IN ('r', 'p')
        ) THEN
            EXECUTE format('DELETE FROM %I WHERE tenant_id = $1', t) USING p_tenant;
        END IF;
    END LOOP;
    DELETE FROM tenants WHERE id = p_tenant;
END
$$;
REVOKE ALL ON FUNCTION agent_tenant_purge(uuid) FROM PUBLIC;
REVOKE ALL ON FUNCTION agent_tenant_purge(uuid) FROM agent_app;
GRANT EXECUTE ON FUNCTION agent_tenant_purge(uuid) TO agent_platform;

-- The plan's cross-tenant reads (the route runs as agent_platform, which owns no tenant table): the members with
-- their "member elsewhere" fact, and the strata stores plus never-created count.
CREATE OR REPLACE FUNCTION agent_tenant_members(p_tenant uuid) RETURNS jsonb
LANGUAGE sql STABLE SECURITY DEFINER
SET search_path = public, pg_temp
AS $$
    SELECT coalesce(jsonb_agg(jsonb_build_object(
               'sub', u.sub,
               'email', coalesce(u.email, ''),
               'roles', to_jsonb(u.roles),
               'elsewhere', EXISTS (SELECT 1 FROM users o WHERE o.sub = u.sub AND o.tenant_id <> u.tenant_id),
               'is_super', 'super_admin' = ANY (u.roles)
           ) ORDER BY u.sub), '[]'::jsonb)
      FROM users u WHERE u.tenant_id = p_tenant
$$;
REVOKE ALL ON FUNCTION agent_tenant_members(uuid) FROM PUBLIC;
GRANT EXECUTE ON FUNCTION agent_tenant_members(uuid) TO agent_platform;

CREATE OR REPLACE FUNCTION agent_tenant_stores(p_tenant uuid) RETURNS jsonb
LANGUAGE sql STABLE SECURITY DEFINER
SET search_path = public, pg_temp
AS $$
    SELECT jsonb_build_object(
        'stores', coalesce((
            SELECT jsonb_agg(jsonb_build_object('key', key, 'strata_store_id', strata_store_id) ORDER BY key)
              FROM knowledge_store WHERE tenant_id = p_tenant AND strata_store_id IS NOT NULL), '[]'::jsonb),
        'generations', coalesce((
            SELECT jsonb_agg(jsonb_build_object('key', s.key, 'strata_store_id', g.strata_store_id)
                             ORDER BY g.created_at)
              FROM store_generation g
              LEFT JOIN knowledge_store s ON s.tenant_id = g.tenant_id AND s.id = g.store_id
             WHERE g.tenant_id = p_tenant AND g.strata_store_id IS NOT NULL), '[]'::jsonb),
        'unbound', (SELECT count(*) FROM knowledge_store WHERE tenant_id = p_tenant AND strata_store_id IS NULL)
    )
$$;
REVOKE ALL ON FUNCTION agent_tenant_stores(uuid) FROM PUBLIC;
GRANT EXECUTE ON FUNCTION agent_tenant_stores(uuid) TO agent_platform;

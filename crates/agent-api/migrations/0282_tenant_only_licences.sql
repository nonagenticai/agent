-- 0282 — licences exist per tenant only (owner ruling 2026-12-14). Forward-only (pre-prod).
--
-- A tenant has one licence (`tenants.licence_id`); members are metered through their usage rows and seats, never
-- licensed themselves. Gate 2, the runtime and `/api/me` already read only the tenant licence; this migration
-- removes the dead per-member licence storage and its SQL branches:
--   - pending member work rows (`mint` / `revoke` in `licence_work_backoff`) are deleted, and `member_entitlement`
--     is dropped (no FK references it; the erase table list no longer names it);
--   - `agent_accept_invite` no longer parks/inserts a member entitlement;
--   - `agent_licence_attribution` always answers the tenant licence (`subject_id` NULL);
--   - `agent_licence_work` / `agent_licence_backoff_prune` / `agent_licence_pending` carry only the parked and
--     tenant work;
--   - `agent_tenant_tables` drops `member_entitlement`.
-- History is never rewritten: `licence_reissue` / `licence_revocation` keep their columns and old rows (old member
-- rows stay readable, new rows are written with holder `tenant` only), `usage_event.license_id` /
-- `subject_id` stay (historical), and the signup-step CHECK keeps accepting the retired `member_licence` value for
-- journal rows written before this migration.
SET LOCAL check_function_bodies = off;

DELETE FROM licence_work_backoff WHERE kind IN ('mint', 'revoke');

CREATE OR REPLACE FUNCTION agent_accept_invite(p_sub text, p_email text, p_name text)
    RETURNS TABLE (o_invite uuid, o_tenant uuid, o_roles text[], o_signup uuid, o_mismatch boolean)
    LANGUAGE plpgsql SECURITY DEFINER
    SET search_path = public, pg_temp
    AS $$
DECLARE
    inv member_invites%ROWTYPE;
BEGIN
    PERFORM pg_advisory_xact_lock(hashtextextended('agent_accept_invite:' || p_sub, 0));
    IF EXISTS (SELECT 1 FROM users u WHERE u.sub = p_sub) THEN
        RETURN;
    END IF;
    SELECT i.* INTO inv
      FROM member_invites i JOIN tenants t ON t.id = i.tenant_id AND t.status = 'active'
     WHERE i.state = 'pending' AND i.expires_at > now()
       AND (i.invitee_sub = p_sub OR (i.invitee_sub IS NULL AND i.email = lower(btrim(p_email))))
     ORDER BY (i.invitee_sub = p_sub) DESC NULLS LAST, i.created_at, i.id
     LIMIT 1
       FOR UPDATE OF i SKIP LOCKED;
    IF NOT FOUND THEN
        RETURN;
    END IF;
    o_invite := inv.id;
    o_tenant := inv.tenant_id;
    o_roles := inv.roles;
    o_signup := inv.signup_id;
    -- A bound invite still needs the verified email to be the invited one (CP `invite_email_mismatch`): nothing is
    -- accepted, the row says so.
    IF inv.email <> lower(btrim(p_email)) THEN
        o_mismatch := true;
        RETURN NEXT;
        RETURN;
    END IF;
    o_mismatch := false;
    UPDATE member_invites m
       SET state = 'accepted', accepted_at = now(), accepted_by = p_sub, invitee_sub = p_sub, updated_at = now()
     WHERE m.id = inv.id;
    INSERT INTO users (sub, tenant_id, roles, display_name, email, origin, added_by, updated_by)
         VALUES (p_sub, inv.tenant_id, inv.roles, p_name, inv.email, 'invite', inv.invited_by, 'invite:' || inv.id);
    RETURN NEXT;
END $$;
REVOKE ALL ON FUNCTION agent_accept_invite(text, text, text) FROM PUBLIC;
GRANT EXECUTE ON FUNCTION agent_accept_invite(text, text, text) TO agent_app;

CREATE OR REPLACE FUNCTION agent_licence_attribution(p_actor text)
    RETURNS TABLE (license_id text, subject_id text)
    LANGUAGE plpgsql STABLE SECURITY DEFINER
    SET search_path = public, pg_temp
    AS $$
DECLARE
    t uuid := app_current_tenant();
BEGIN
    IF t IS NULL THEN
        RAISE EXCEPTION 'agent_licence_attribution needs app.current_tenant' USING ERRCODE = '42501';
    END IF;
    RETURN QUERY SELECT tn.licence_id, NULL::text FROM tenants tn WHERE tn.id = t;
END
$$;
REVOKE ALL ON FUNCTION agent_licence_attribution(text) FROM PUBLIC;
GRANT EXECUTE ON FUNCTION agent_licence_attribution(text) TO agent_app;

CREATE OR REPLACE FUNCTION agent_licence_work(p_limit bigint)
    RETURNS TABLE (kind text, tenant_id uuid, item text)
    LANGUAGE sql STABLE SECURITY DEFINER
    SET search_path = public, pg_temp
    AS $$
        (SELECT 'parked'::text, t.id, p.id
           FROM tenants t CROSS JOIN LATERAL unnest(t.licence_revoke_pending) AS p (id)
           LEFT JOIN licence_work_backoff b
                  ON b.kind = 'parked' AND b.tenant_id = t.id AND b.item = p.id
          WHERE b.next_attempt_at IS NULL OR b.next_attempt_at <= now()
          ORDER BY b.next_attempt_at NULLS FIRST, t.id, p.id LIMIT p_limit)
        UNION ALL
        (SELECT 'tenant'::text, t.id, NULL::text
           FROM tenants t
           LEFT JOIN licence_work_backoff b
                  ON b.kind = 'tenant' AND b.tenant_id = t.id AND b.item = ''
          WHERE t.status = 'active' AND t.licence_id IS NULL AND NOT t.platform_owned
            AND (b.next_attempt_at IS NULL OR b.next_attempt_at <= now())
          ORDER BY b.next_attempt_at NULLS FIRST, t.created_at LIMIT p_limit)
    $$;
REVOKE ALL ON FUNCTION agent_licence_work(bigint) FROM PUBLIC;
GRANT EXECUTE ON FUNCTION agent_licence_work(bigint) TO agent_platform;

CREATE OR REPLACE FUNCTION agent_licence_backoff_prune() RETURNS bigint
    LANGUAGE sql VOLATILE SECURITY DEFINER
    SET search_path = public, pg_temp
    AS $$
        WITH gone AS (
            DELETE FROM licence_work_backoff b
             WHERE NOT CASE b.kind
                 WHEN 'parked' THEN EXISTS (
                     SELECT 1 FROM tenants t WHERE t.id = b.tenant_id AND b.item = ANY (t.licence_revoke_pending))
                 WHEN 'tenant' THEN EXISTS (
                     SELECT 1 FROM tenants t WHERE t.id = b.tenant_id AND t.status = 'active' AND t.licence_id IS NULL
                        AND NOT t.platform_owned)
                 WHEN 'app_licence' THEN EXISTS (
                     SELECT 1 FROM tenants t WHERE t.id = b.tenant_id AND t.status = 'active' AND NOT t.platform_owned
                        AND (SELECT count(*) FROM tenant_app_licence a WHERE a.tenant_id = t.id AND a.provisioned_at IS NOT NULL) < 3)
                 ELSE false
             END
            RETURNING 1
        )
        SELECT count(*) FROM gone
    $$;
REVOKE ALL ON FUNCTION agent_licence_backoff_prune() FROM PUBLIC;
GRANT EXECUTE ON FUNCTION agent_licence_backoff_prune() TO agent_platform;

CREATE OR REPLACE FUNCTION agent_licence_pending()
    RETURNS TABLE (tenant_id uuid, pending_seconds double precision)
    LANGUAGE sql STABLE SECURITY DEFINER
    SET search_path = pg_catalog, public, pg_temp
    AS $$
        SELECT t.id,
               GREATEST(0, COALESCE(EXTRACT(EPOCH FROM now() -
                   (SELECT LEAST(t.updated_at, b.first_failed_at)
                      FROM (SELECT 1) one
                      LEFT JOIN licence_work_backoff b
                             ON b.kind = 'tenant' AND b.tenant_id = t.id AND b.item = ''
                     WHERE t.licence_id IS NULL)
               )::double precision, 0))
          FROM tenants t
         WHERE t.status = 'active' AND NOT t.platform_owned
         ORDER BY t.id
    $$;
REVOKE ALL ON FUNCTION agent_licence_pending() FROM PUBLIC;
GRANT EXECUTE ON FUNCTION agent_licence_pending() TO agent_platform;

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
    'licence_work_backoff', 'llm_provider', 'llm_use_binding', 'mcp_task_answers',    'member_invites', 'member_session', 'member_view_as', 'metering_outbox', 'model_change_job',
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

DROP TABLE member_entitlement;

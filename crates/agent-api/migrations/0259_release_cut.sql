-- 0259 — the release cut becomes a durable background job (owner decision 2026-12-01: fix the >100 s cut through
-- the edge both ways). A cut runs `prepare_cut` (pack refresh) plus the full compile; on a big base that outlives
-- Cloudflare's 100 s origin cap, so the request used to 504 while the cut itself succeeded. The route now inserts a
-- row here and answers 202; a leased worker (crate::release::cut_worker) runs the same `approve::approve` and commits
-- the release and this row together, so the console and the proof poll instead of holding a request open.
--
-- One active cut per job (partial unique index): a second POST gets the active one (identical input) or 409
-- `cut_in_progress`. The claim functions are SECURITY DEFINER like the 0190 lease claims: the worker has no tenant
-- scope at boot. The worker locks this row FOR UPDATE inside the approve transaction, so a claim cannot start a
-- second compile while a finalize is committing; a crashed holder's lease lapses and the sweep reclaims it.
-- `attempts` caps crash loops at 3; `release_cut_expire()` marks the exhausted row failed, never silently drops it.

CREATE TABLE IF NOT EXISTS release_cut (
    id            uuid PRIMARY KEY DEFAULT uuidv7(),
    tenant_id     uuid NOT NULL REFERENCES tenants (id) ON DELETE CASCADE,
    job_id        uuid NOT NULL REFERENCES jobs (id) ON DELETE CASCADE,
    job_key       text NOT NULL CHECK (btrim(job_key) <> ''),
    -- Who asked: {sub, actor, platform} — the worker rebuilds the audit actor and `approved_by` from this.
    requested_by  jsonb NOT NULL CHECK (jsonb_typeof(requested_by) = 'object'),
    -- The POST body the worker replays: {apply, selection_seen_at, adopt_pins}.
    input         jsonb NOT NULL CHECK (jsonb_typeof(input) = 'object'),
    state         text NOT NULL DEFAULT 'queued' CHECK (state IN ('queued', 'running', 'succeeded', 'failed')),
    phase         text CHECK (phase IN ('preparing', 'compiling', 'applying')),
    -- Which compile cache served the cut (compiled | l1 | l2): deterministic evidence for the durable cache,
    -- recorded on failures too (a refused cut still compiled before its refusal).
    cache_source  text CHECK (cache_source IN ('compiled', 'l1', 'l2')),
    release_id    text,
    -- {release: <summary row>, created, applied}; null until succeeded.
    result        jsonb,
    -- {code, message, details?}; null unless failed.
    error         jsonb,
    attempts      integer NOT NULL DEFAULT 0 CHECK (attempts >= 0),
    lease_owner   text,
    leased_until  timestamptz,
    heartbeat_at  timestamptz,
    created_at    timestamptz NOT NULL DEFAULT clock_timestamp(),
    updated_at    timestamptz NOT NULL DEFAULT clock_timestamp(),
    CONSTRAINT release_cut_lease_pair CHECK ((lease_owner IS NULL) = (leased_until IS NULL))
);
CREATE UNIQUE INDEX IF NOT EXISTS release_cut_one_active ON release_cut (job_id)
    WHERE state IN ('queued', 'running');
CREATE INDEX IF NOT EXISTS release_cut_claim ON release_cut (state, leased_until);
ALTER TABLE release_cut ENABLE ROW LEVEL SECURITY;
DROP POLICY IF EXISTS tenant_isolation ON release_cut;
CREATE POLICY tenant_isolation ON release_cut FOR ALL
    USING (tenant_id = app_current_tenant()) WITH CHECK (tenant_id = app_current_tenant());
REVOKE ALL ON release_cut FROM PUBLIC;
REVOKE ALL ON release_cut FROM agent_app, agent_runtime;
GRANT SELECT, INSERT, UPDATE ON release_cut TO agent_app;

-- The cuts the worker may take: queued/running, no live lease, attempts left.
CREATE OR REPLACE FUNCTION release_cut_open() RETURNS TABLE (id uuid, tenant_id uuid, job_id uuid)
LANGUAGE sql STABLE SECURITY DEFINER
SET search_path = pg_catalog, public, pg_temp
AS $$
    SELECT c.id, c.tenant_id, c.job_id FROM release_cut c
     WHERE c.state IN ('queued', 'running')
       AND (c.leased_until IS NULL OR c.leased_until < now())
       AND c.attempts < 3
     ORDER BY c.created_at, c.id
$$;

-- Take a cut: state running + phase preparing, one attempt spent. Never re-grants to the live holder.
CREATE OR REPLACE FUNCTION release_cut_claim(p_id uuid, p_owner text, p_ttl_secs integer) RETURNS boolean
LANGUAGE sql VOLATILE SECURITY DEFINER
SET search_path = pg_catalog, public, pg_temp
AS $$
    WITH u AS (
        UPDATE release_cut
           SET state = 'running', phase = 'preparing', attempts = attempts + 1,
               lease_owner = p_owner, leased_until = now() + make_interval(secs => p_ttl_secs),
               heartbeat_at = now(), updated_at = now()
         WHERE id = p_id AND state IN ('queued', 'running') AND attempts < 3
           AND (leased_until IS NULL OR leased_until < now())
        RETURNING 1)
    SELECT EXISTS (SELECT 1 FROM u)
$$;

CREATE OR REPLACE FUNCTION release_cut_renew(p_id uuid, p_owner text, p_ttl_secs integer) RETURNS boolean
LANGUAGE sql VOLATILE SECURITY DEFINER
SET search_path = pg_catalog, public, pg_temp
AS $$
    WITH u AS (
        UPDATE release_cut
           SET leased_until = now() + make_interval(secs => p_ttl_secs), heartbeat_at = now()
         WHERE id = p_id AND lease_owner = p_owner AND state = 'running'
        RETURNING 1)
    SELECT EXISTS (SELECT 1 FROM u)
$$;

CREATE OR REPLACE FUNCTION release_cut_release(p_id uuid, p_owner text) RETURNS boolean
LANGUAGE sql VOLATILE SECURITY DEFINER
SET search_path = pg_catalog, public, pg_temp
AS $$
    WITH u AS (
        UPDATE release_cut SET lease_owner = NULL, leased_until = NULL, updated_at = now()
         WHERE id = p_id AND lease_owner = p_owner AND state IN ('queued', 'running')
        RETURNING 1)
    SELECT EXISTS (SELECT 1 FROM u)
$$;

-- A cut that spent all three attempts with no live lease is failed explicitly (the sweep calls this).
CREATE OR REPLACE FUNCTION release_cut_expire() RETURNS integer
LANGUAGE sql VOLATILE SECURITY DEFINER
SET search_path = pg_catalog, public, pg_temp
AS $$
    WITH u AS (
        UPDATE release_cut
           SET state = 'failed',
               error = jsonb_build_object('code', 'cut_attempts_exhausted',
                                          'message', 'The cut did not finish after three attempts; start it again.'),
               lease_owner = NULL, leased_until = NULL, updated_at = now()
         WHERE state IN ('queued', 'running') AND attempts >= 3
           AND (leased_until IS NULL OR leased_until < now())
        RETURNING 1)
    SELECT count(*)::int FROM u
$$;

REVOKE ALL ON FUNCTION release_cut_open(), release_cut_claim(uuid, text, integer),
    release_cut_renew(uuid, text, integer), release_cut_release(uuid, text), release_cut_expire() FROM PUBLIC;
GRANT EXECUTE ON FUNCTION release_cut_open(), release_cut_claim(uuid, text, integer),
    release_cut_renew(uuid, text, integer), release_cut_release(uuid, text), release_cut_expire() TO agent_app;

-- Erasure: the new tenant table joins the purge list (tests/tenant_erase.rs asserts the list is complete).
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

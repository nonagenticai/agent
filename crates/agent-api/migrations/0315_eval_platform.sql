-- 0315 — the evaluation platform (docs/plans/agent-eval-platform.md): versioned eval instruments, deterministic and
-- judge graders, runs with per-slot results and append-only attempt errors, raw traces for regrade, human-only
-- sign-offs bound to the instrument digest, and the hillclimb plan/round tables. Inspired by conveyor's S19/S20
-- eval + climb subsystem (`migrations/0026_s19_eval.sql`, `0029_s20_eval_climb_report.sql`), scoped per tenant +
-- job like every other job-design table (0143, 0172).
--
-- Forward-only, drift-tolerant (IF NOT EXISTS, DROP … IF EXISTS + ADD, REVOKE ALL + GRANT). References only existing
-- objects: `jobs`, `tenants`, `usage_event` (0064/0287), `app_current_tenant()`, `app_current_job()` and the
-- `agent_app` role.
--
-- Invariants carried in the schema:
--   * `eval_case.expected` is the write-only answer key: no view selects it; the API's case view struct has no such
--     field (`crate::eval::store::CaseView`), and isolation tests assert it never appears in a response.
--   * `eval_version` rows are immutable (SELECT, INSERT only for agent_app); the version's `digest` is recomputed
--     from the current rows (`crate::eval::instrument_digest`), so editing a case or a metric voids every sign-off
--     and forces a new version.
--   * `eval_attempt_error` is append-only and does NOT share the result slot's uniqueness: a failed attempt never
--     occupies a slot.
--   * No cost column and no stored report: spend is summed from `usage_event` (`source = 'eval'`, `eval_run_id`) and
--     the report is derived in Rust (`crate::eval::report`).
--   * A sign-off is bound to the artifact digest it signed; one pending sign-off per (instrument, gate) through a
--     partial unique index (Postgres treats NULLs as distinct in a UNIQUE constraint).

-- ── eval_instrument ──────────────────────────────────────────────────────────────────────────────
CREATE TABLE IF NOT EXISTS eval_instrument (
    id                 uuid NOT NULL DEFAULT gen_random_uuid() PRIMARY KEY,
    tenant_id          uuid NOT NULL DEFAULT app_current_tenant(),
    job_id             uuid NOT NULL DEFAULT app_current_job(),
    name               text NOT NULL CHECK (btrim(name) <> '' AND char_length(name) <= 200),
    purpose            text NOT NULL DEFAULT '' CHECK (char_length(purpose) <= 4000),
    subject_kind       text NOT NULL CHECK (subject_kind IN (
        'scripted', 'chat_turn', 'gate_point', 'prompt', 'instructions', 'knowledge_retrieval', 'release')),
    entry_point        text NOT NULL DEFAULT '' CHECK (char_length(entry_point) <= 200),
    model_ref          text NOT NULL DEFAULT '' CHECK (char_length(model_ref) <= 200),
    prompt_ref         text NOT NULL DEFAULT '' CHECK (char_length(prompt_ref) <= 200),
    inputs_schema      jsonb NOT NULL DEFAULT '{}'::jsonb
                       CHECK (jsonb_typeof(inputs_schema) = 'object' AND length(inputs_schema::text) <= 8192),
    status             text NOT NULL DEFAULT 'draft' CHECK (status IN ('draft', 'running', 'climbing', 'retired')),
    current_version_id uuid,
    split_sha256       text CHECK (split_sha256 IS NULL OR split_sha256 ~ '^[0-9a-f]{64}$'),
    split_locked_at    timestamptz,
    created_by         text NOT NULL CHECK (btrim(created_by) <> ''),
    created_at         timestamptz NOT NULL DEFAULT now(),
    updated_at         timestamptz NOT NULL DEFAULT now(),
    CONSTRAINT eval_instrument_job FOREIGN KEY (tenant_id, job_id) REFERENCES jobs (tenant_id, id),
    CONSTRAINT eval_instrument_name_unique UNIQUE (tenant_id, job_id, name),
    CONSTRAINT eval_instrument_id_unique UNIQUE (tenant_id, job_id, id),
    CONSTRAINT eval_instrument_split_pair CHECK ((split_sha256 IS NULL) = (split_locked_at IS NULL))
);

-- ── eval_version ─────────────────────────────────────────────────────────────────────────────────
CREATE TABLE IF NOT EXISTS eval_version (
    id               uuid NOT NULL DEFAULT gen_random_uuid() PRIMARY KEY,
    tenant_id        uuid NOT NULL DEFAULT app_current_tenant(),
    job_id           uuid NOT NULL DEFAULT app_current_job(),
    instrument_id    uuid NOT NULL,
    ordinal          integer NOT NULL CHECK (ordinal >= 1),
    digest           text NOT NULL CHECK (digest ~ '^sha256:[0-9a-f]{64}$'),
    split_sha256     text CHECK (split_sha256 IS NULL OR split_sha256 ~ '^[0-9a-f]{64}$'),
    split_locked_at  timestamptz,
    prices           jsonb NOT NULL DEFAULT '{}'::jsonb CHECK (jsonb_typeof(prices) = 'object'),
    environment_pins jsonb NOT NULL DEFAULT '{}'::jsonb CHECK (jsonb_typeof(environment_pins) = 'object'),
    note             text NOT NULL DEFAULT '' CHECK (char_length(note) <= 4000),
    created_by       text NOT NULL CHECK (btrim(created_by) <> ''),
    created_at       timestamptz NOT NULL DEFAULT now(),
    CONSTRAINT eval_version_instrument FOREIGN KEY (instrument_id) REFERENCES eval_instrument (id),
    CONSTRAINT eval_version_ordinal_unique UNIQUE (tenant_id, job_id, instrument_id, ordinal),
    CONSTRAINT eval_version_split_pair CHECK ((split_sha256 IS NULL) = (split_locked_at IS NULL))
);

-- ── eval_case ────────────────────────────────────────────────────────────────────────────────────
CREATE TABLE IF NOT EXISTS eval_case (
    id              uuid NOT NULL DEFAULT gen_random_uuid() PRIMARY KEY,
    tenant_id       uuid NOT NULL DEFAULT app_current_tenant(),
    job_id          uuid NOT NULL DEFAULT app_current_job(),
    instrument_id   uuid NOT NULL,
    ordinal         integer NOT NULL CHECK (ordinal >= 0),
    input           jsonb NOT NULL CHECK (jsonb_typeof(input) = 'object' AND length(input::text) <= 16384),
    expected        jsonb,
    tags            text[] NOT NULL DEFAULT '{}',
    source          text NOT NULL DEFAULT 'handwritten'
                    CHECK (source IN ('production', 'ticket', 'bdd', 'handwritten', 'synthesized')),
    gold_provenance text NOT NULL DEFAULT 'human_written'
                    CHECK (gold_provenance IN ('human_written', 'human_verified', 'model')),
    split           text NOT NULL DEFAULT 'none' CHECK (split IN ('train', 'test', 'none')),
    meta            jsonb NOT NULL DEFAULT '{}'::jsonb CHECK (jsonb_typeof(meta) = 'object'),
    created_at      timestamptz NOT NULL DEFAULT now(),
    updated_at      timestamptz NOT NULL DEFAULT now(),
    CONSTRAINT eval_case_instrument FOREIGN KEY (instrument_id) REFERENCES eval_instrument (id),
    CONSTRAINT eval_case_ordinal_unique UNIQUE (tenant_id, job_id, instrument_id, ordinal)
);
CREATE INDEX IF NOT EXISTS eval_case_instrument_idx ON eval_case (tenant_id, job_id, instrument_id, ordinal);

-- ── eval_metric ──────────────────────────────────────────────────────────────────────────────────
CREATE TABLE IF NOT EXISTS eval_metric (
    id            uuid NOT NULL DEFAULT gen_random_uuid() PRIMARY KEY,
    tenant_id     uuid NOT NULL DEFAULT app_current_tenant(),
    job_id        uuid NOT NULL DEFAULT app_current_job(),
    instrument_id uuid NOT NULL,
    key           text NOT NULL CHECK (key ~ '^[a-z][a-z0-9_]{0,63}$'),
    role          text NOT NULL CHECK (role IN ('quality', 'perf')),
    kind          text NOT NULL CHECK (kind IN ('binary', 'judge', 'float')),
    better        text NOT NULL DEFAULT 'higher' CHECK (better IN ('higher', 'lower')),
    label         text NOT NULL CHECK (btrim(label) <> '' AND char_length(label) <= 40),
    unit          text CHECK (unit IS NULL OR char_length(unit) <= 20),
    grader_kind   text NOT NULL
                  CHECK (grader_kind IN ('deterministic', 'rubric', 'pairwise', 'gate_judge', 'human', 'none')),
    grader        jsonb NOT NULL DEFAULT '{}'::jsonb
                  CHECK (jsonb_typeof(grader) = 'object' AND length(grader::text) <= 8192),
    rubric        text,
    ordinal       integer NOT NULL CHECK (ordinal >= 0),
    created_at    timestamptz NOT NULL DEFAULT now(),
    updated_at    timestamptz NOT NULL DEFAULT now(),
    CONSTRAINT eval_metric_instrument FOREIGN KEY (instrument_id) REFERENCES eval_instrument (id),
    CONSTRAINT eval_metric_key_unique UNIQUE (tenant_id, job_id, instrument_id, key),
    CONSTRAINT eval_metric_perf_ungraded CHECK (role = 'quality' OR grader_kind = 'none'),
    CONSTRAINT eval_metric_rubric_required
        CHECK (grader_kind NOT IN ('rubric', 'pairwise') OR (rubric IS NOT NULL AND btrim(rubric) <> ''))
);
CREATE INDEX IF NOT EXISTS eval_metric_instrument_idx ON eval_metric (tenant_id, job_id, instrument_id, ordinal);

-- ── eval_run ─────────────────────────────────────────────────────────────────────────────────────
CREATE TABLE IF NOT EXISTS eval_run (
    id                 uuid NOT NULL DEFAULT gen_random_uuid() PRIMARY KEY,
    tenant_id          uuid NOT NULL DEFAULT app_current_tenant(),
    job_id             uuid NOT NULL DEFAULT app_current_job(),
    instrument_id      uuid NOT NULL,
    version_id         uuid NOT NULL,
    variant            text NOT NULL CHECK (variant = 'baseline' OR variant ~ '^v[1-9][0-9]{0,8}$'),
    round              integer NOT NULL DEFAULT 0 CHECK (round >= 0),
    mode               text NOT NULL DEFAULT 'full' CHECK (mode IN ('pilot', 'full')),
    reps               integer NOT NULL DEFAULT 1 CHECK (reps >= 1 AND reps <= 20),
    case_count         integer NOT NULL DEFAULT 0 CHECK (case_count >= 0),
    status             text NOT NULL DEFAULT 'queued'
                       CHECK (status IN ('queued', 'running', 'partial', 'complete', 'void', 'cancelled')),
    change_md          text,
    change_patch       text CHECK (change_patch IS NULL OR char_length(change_patch) <= 262144),
    candidate_ref      text CHECK (candidate_ref IS NULL OR char_length(candidate_ref) <= 500),
    summary            jsonb NOT NULL DEFAULT '{}'::jsonb CHECK (jsonb_typeof(summary) = 'object'),
    narrative_md       text,
    environment        jsonb NOT NULL DEFAULT '{}'::jsonb CHECK (jsonb_typeof(environment) = 'object'),
    instrument_digest  text CHECK (instrument_digest IS NULL OR instrument_digest ~ '^sha256:[0-9a-f]{64}$'),
    noise_floor        double precision CHECK (noise_floor IS NULL OR noise_floor >= 0),
    cost_ceiling_cents integer CHECK (cost_ceiling_cents IS NULL OR cost_ceiling_cents >= 0),
    created_by         text NOT NULL CHECK (btrim(created_by) <> ''),
    created_at         timestamptz NOT NULL DEFAULT now(),
    started_at         timestamptz,
    finished_at        timestamptz,
    updated_at         timestamptz NOT NULL DEFAULT now(),
    CONSTRAINT eval_run_instrument FOREIGN KEY (instrument_id) REFERENCES eval_instrument (id),
    CONSTRAINT eval_run_version FOREIGN KEY (version_id) REFERENCES eval_version (id),
    CONSTRAINT eval_run_variant_unique UNIQUE (tenant_id, job_id, instrument_id, variant)
);
CREATE INDEX IF NOT EXISTS eval_run_instrument_idx
    ON eval_run (tenant_id, job_id, instrument_id, round DESC, created_at DESC);

-- ── eval_case_result ─────────────────────────────────────────────────────────────────────────────
-- One row per (run, case, rep) slot. A failed attempt never writes here (`eval_attempt_error`).
CREATE TABLE IF NOT EXISTS eval_case_result (
    id                  uuid NOT NULL DEFAULT gen_random_uuid() PRIMARY KEY,
    tenant_id           uuid NOT NULL DEFAULT app_current_tenant(),
    job_id              uuid NOT NULL DEFAULT app_current_job(),
    run_id              uuid NOT NULL,
    case_id             uuid NOT NULL,
    rep                 integer NOT NULL CHECK (rep >= 0),
    status              text NOT NULL CHECK (status IN ('ok', 'truncated', 'pending_label')),
    grade               jsonb NOT NULL DEFAULT '{}'::jsonb CHECK (jsonb_typeof(grade) = 'object'),
    explanation         jsonb NOT NULL DEFAULT '{}'::jsonb CHECK (jsonb_typeof(explanation) = 'object'),
    served_model        text NOT NULL DEFAULT '',
    usage               jsonb NOT NULL DEFAULT '{}'::jsonb CHECK (jsonb_typeof(usage) = 'object'),
    latency_ms          integer NOT NULL DEFAULT 0 CHECK (latency_ms >= 0),
    operation_call_ids  text[] NOT NULL DEFAULT '{}',
    gate_evaluation_ids bigint[] NOT NULL DEFAULT '{}',
    judge_usage         jsonb CHECK (judge_usage IS NULL OR jsonb_typeof(judge_usage) = 'object'),
    judge_model         text,
    human_score         double precision CHECK (human_score IS NULL OR (human_score >= 0 AND human_score <= 1)),
    created_at          timestamptz NOT NULL DEFAULT now(),
    CONSTRAINT eval_case_result_run FOREIGN KEY (run_id) REFERENCES eval_run (id),
    CONSTRAINT eval_case_result_case FOREIGN KEY (case_id) REFERENCES eval_case (id),
    CONSTRAINT eval_case_result_slot UNIQUE (tenant_id, job_id, run_id, case_id, rep),
    CONSTRAINT eval_case_result_pending CHECK (status <> 'pending_label' OR human_score IS NULL)
);
CREATE INDEX IF NOT EXISTS eval_case_result_run_idx ON eval_case_result (tenant_id, job_id, run_id, case_id, rep);

-- ── eval_attempt_error ───────────────────────────────────────────────────────────────────────────
-- Append-only: one row per failed attempt. A later success writes `eval_case_result` and leaves these in place.
CREATE TABLE IF NOT EXISTS eval_attempt_error (
    id            uuid NOT NULL DEFAULT gen_random_uuid() PRIMARY KEY,
    tenant_id     uuid NOT NULL DEFAULT app_current_tenant(),
    job_id        uuid NOT NULL DEFAULT app_current_job(),
    run_id        uuid NOT NULL,
    case_id       uuid NOT NULL,
    rep           integer NOT NULL CHECK (rep >= 0),
    attempt       integer NOT NULL CHECK (attempt >= 1),
    failure_class text NOT NULL CHECK (failure_class IN (
        'refusal', 'harness', 'serving', 'timeout', 'served_model_mismatch', 'grader', 'gate_error', 'tool_error')),
    message       text NOT NULL CHECK (char_length(message) <= 2000),
    usage         jsonb CHECK (usage IS NULL OR jsonb_typeof(usage) = 'object'),
    created_at    timestamptz NOT NULL DEFAULT now(),
    CONSTRAINT eval_attempt_error_run FOREIGN KEY (run_id) REFERENCES eval_run (id),
    CONSTRAINT eval_attempt_error_case FOREIGN KEY (case_id) REFERENCES eval_case (id),
    CONSTRAINT eval_attempt_error_unique UNIQUE (tenant_id, job_id, run_id, case_id, rep, attempt)
);
CREATE INDEX IF NOT EXISTS eval_attempt_error_run_idx
    ON eval_attempt_error (tenant_id, job_id, run_id, failure_class);

-- ── eval_trace ───────────────────────────────────────────────────────────────────────────────────
-- One trace per result slot: the turns, the raw subject output the grader and any regrade read, its hash.
CREATE TABLE IF NOT EXISTS eval_trace (
    id         uuid NOT NULL DEFAULT gen_random_uuid() PRIMARY KEY,
    tenant_id  uuid NOT NULL DEFAULT app_current_tenant(),
    job_id     uuid NOT NULL DEFAULT app_current_job(),
    run_id     uuid NOT NULL,
    case_id    uuid NOT NULL,
    rep        integer NOT NULL CHECK (rep >= 0),
    turns      jsonb NOT NULL CHECK (jsonb_typeof(turns) = 'array'),
    raw_output text NOT NULL CHECK (char_length(raw_output) <= 1048576),
    sha256     text NOT NULL CHECK (sha256 ~ '^[0-9a-f]{64}$'),
    bytes      integer NOT NULL CHECK (bytes >= 0 AND bytes <= 1048576),
    created_at timestamptz NOT NULL DEFAULT now(),
    CONSTRAINT eval_trace_run FOREIGN KEY (run_id) REFERENCES eval_run (id),
    CONSTRAINT eval_trace_case FOREIGN KEY (case_id) REFERENCES eval_case (id),
    CONSTRAINT eval_trace_slot UNIQUE (tenant_id, job_id, run_id, case_id, rep),
    CONSTRAINT eval_trace_roles CHECK (NOT jsonb_path_exists(turns, '$[*] ? (@.role != "system" &&
        @.role != "user" && @.role != "assistant" && @.role != "tool_call" && @.role != "tool_result")'))
);

-- ── eval_signoff ─────────────────────────────────────────────────────────────────────────────────
-- A sign-off is bound to the artifact digest it signed. `decided_by` is always a human (the route that decides
-- takes a member's person token only; a service account never resolves a TenantCtx).
CREATE TABLE IF NOT EXISTS eval_signoff (
    id              uuid NOT NULL DEFAULT gen_random_uuid() PRIMARY KEY,
    tenant_id       uuid NOT NULL DEFAULT app_current_tenant(),
    job_id          uuid NOT NULL DEFAULT app_current_job(),
    instrument_id   uuid NOT NULL,
    version_id      uuid,
    climb_id        uuid,
    run_id          uuid,
    gate            text NOT NULL CHECK (gate IN (
        'eval_inputs', 'eval_grading', 'eval_cost', 'eval_harness', 'eval_climb_plan', 'eval_climb_round')),
    status          text NOT NULL DEFAULT 'pending' CHECK (status IN ('pending', 'approved', 'rejected')),
    artifact_sha256 text NOT NULL CHECK (btrim(artifact_sha256) <> '' AND char_length(artifact_sha256) <= 128),
    requested_by    text NOT NULL CHECK (btrim(requested_by) <> ''),
    requested_at    timestamptz NOT NULL DEFAULT now(),
    note            text NOT NULL DEFAULT '' CHECK (char_length(note) <= 4000),
    decided_by      text,
    decided_at      timestamptz,
    decision_note   text CHECK (decision_note IS NULL OR char_length(decision_note) <= 4000),
    CONSTRAINT eval_signoff_instrument FOREIGN KEY (instrument_id) REFERENCES eval_instrument (id),
    CONSTRAINT eval_signoff_decided CHECK (
        (status = 'pending' AND decided_by IS NULL AND decided_at IS NULL)
        OR (status <> 'pending' AND decided_by IS NOT NULL AND decided_at IS NOT NULL))
);
CREATE UNIQUE INDEX IF NOT EXISTS eval_signoff_one_pending
    ON eval_signoff (tenant_id, job_id, instrument_id, gate) WHERE status = 'pending';
CREATE INDEX IF NOT EXISTS eval_signoff_instrument_idx
    ON eval_signoff (tenant_id, job_id, instrument_id, gate, requested_at DESC);

-- ── eval_climb ───────────────────────────────────────────────────────────────────────────────────
CREATE TABLE IF NOT EXISTS eval_climb (
    id                 uuid NOT NULL DEFAULT gen_random_uuid() PRIMARY KEY,
    tenant_id          uuid NOT NULL DEFAULT app_current_tenant(),
    job_id             uuid NOT NULL DEFAULT app_current_job(),
    instrument_id      uuid NOT NULL,
    version_id         uuid NOT NULL,
    goal               jsonb NOT NULL CHECK (jsonb_typeof(goal) = 'object'),
    direction          text NOT NULL CHECK (direction IN ('higher', 'lower')),
    reps               integer NOT NULL DEFAULT 1 CHECK (reps >= 1 AND reps <= 20),
    stopping           text NOT NULL DEFAULT 'plateau' CHECK (stopping IN ('plateau', 'rounds', 'manual')),
    plateau_k          integer NOT NULL DEFAULT 3 CHECK (plateau_k >= 3),
    max_rounds         integer CHECK (max_rounds IS NULL OR max_rounds >= 1),
    delta              double precision NOT NULL CHECK (delta > 0),
    off_limits         text[] NOT NULL DEFAULT '{}',
    approve_each_round boolean NOT NULL DEFAULT true,
    cost_ceiling_cents integer CHECK (cost_ceiling_cents IS NULL OR cost_ceiling_cents >= 0),
    current_round      integer NOT NULL DEFAULT 0 CHECK (current_round >= 0),
    best_round         integer CHECK (best_round IS NULL OR best_round >= 1),
    best_test_score    double precision,
    status             text NOT NULL DEFAULT 'planned'
                       CHECK (status IN ('planned', 'running', 'plateaued', 'stopped')),
    narrative_md       text,
    created_by         text NOT NULL CHECK (btrim(created_by) <> ''),
    created_at         timestamptz NOT NULL DEFAULT now(),
    updated_at         timestamptz NOT NULL DEFAULT now(),
    CONSTRAINT eval_climb_instrument FOREIGN KEY (instrument_id) REFERENCES eval_instrument (id),
    CONSTRAINT eval_climb_version FOREIGN KEY (version_id) REFERENCES eval_version (id),
    CONSTRAINT eval_climb_rounds CHECK ((stopping = 'rounds') = (max_rounds IS NOT NULL))
);

-- ── RLS + grants (tenant_isolation + restrictive job_scope, as 0143/0172) ─────────────────────────
DO $$
DECLARE
    t text;
BEGIN
    FOREACH t IN ARRAY ARRAY['eval_instrument', 'eval_version', 'eval_case', 'eval_metric', 'eval_run',
                             'eval_case_result', 'eval_attempt_error', 'eval_trace', 'eval_signoff',
                             'eval_climb'] LOOP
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

REVOKE ALL ON eval_instrument, eval_version, eval_case, eval_metric, eval_run, eval_case_result,
    eval_attempt_error, eval_trace, eval_signoff, eval_climb FROM PUBLIC;
REVOKE ALL ON eval_instrument, eval_version, eval_case, eval_metric, eval_run, eval_case_result,
    eval_attempt_error, eval_trace, eval_signoff, eval_climb FROM agent_app;

GRANT SELECT, INSERT, UPDATE, DELETE
    ON eval_instrument, eval_case, eval_metric, eval_run, eval_case_result, eval_signoff, eval_climb
    TO agent_app;
-- Immutable versions and append-only attempt rows: no UPDATE, no DELETE for the app role.
GRANT SELECT, INSERT ON eval_version, eval_attempt_error, eval_trace TO agent_app;
-- A slot's trace is one row per (run, case, rep): when a slot is retried the app replaces only the captured
-- output columns (turns/raw_output/sha256/bytes) — never the slot keys, the tenant or the job — and never deletes.
GRANT UPDATE (turns, raw_output, sha256, bytes) ON eval_trace TO agent_app;

-- ── cost ledger link (`usage_event`, 0064/0287) ───────────────────────────────────────────────────
-- Eval model calls are metered with source 'eval' and the run they belong to. A row with source 'eval' always
-- names its run; any other source never carries `eval_run_id`. Existing rows (source <> 'eval', column NULL)
-- satisfy the check. Spend is summed at read time — no cost column is added anywhere.
ALTER TABLE usage_event DROP CONSTRAINT IF EXISTS usage_event_source_check;
ALTER TABLE usage_event
    ADD CONSTRAINT usage_event_source_check CHECK (source IN (
        'turn', 'staff_test', 'generator', 'discovery', 'validation', 'gate', 'authoring', 'eval'));
ALTER TABLE usage_event ADD COLUMN IF NOT EXISTS eval_run_id uuid;
ALTER TABLE usage_event DROP CONSTRAINT IF EXISTS usage_event_eval_run_check;
ALTER TABLE usage_event
    ADD CONSTRAINT usage_event_eval_run_check CHECK ((source = 'eval') = (eval_run_id IS NOT NULL));
CREATE INDEX IF NOT EXISTS usage_event_eval_run
    ON usage_event (tenant_id, job_id, eval_run_id) WHERE eval_run_id IS NOT NULL;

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
    'eval_trace', 'eval_case_result', 'eval_attempt_error', 'eval_run', 'eval_climb', 'eval_signoff',
    'eval_metric', 'eval_case', 'eval_version', 'eval_instrument',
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

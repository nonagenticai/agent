-- 0288 — Job Authoring Assistant hardening (follow-up to 0287; DESIGN.md §5.4).
--
-- 0287 is already committed on the lane and may have been applied to persistent local/pre-prod databases,
-- so its checksum stays immutable: every Session 8 hardening column, constraint and index lives here.
-- 0288 alters 0287's authoring tables, so it applies after 0287 in both fresh (number) and production
-- (B4-after-main) order — tests/b4/migration_order.rs lists it in B4_HIGH next to 0287.

-- One running admin turn per session (cleared when the turn ends; a claim older than 5 minutes is taken over).
ALTER TABLE authoring_session
    ADD COLUMN IF NOT EXISTS turn_started_at timestamptz;
CREATE INDEX IF NOT EXISTS authoring_session_leaf_store_idx
    ON authoring_session (tenant_id, leaf_store_id) WHERE leaf_store_id IS NOT NULL;

-- Structured classification candidates persisted on the turn for the admin's candidate cards and pick control.
ALTER TABLE authoring_turn
    ADD COLUMN IF NOT EXISTS candidates jsonb NOT NULL DEFAULT '[]'
        CHECK (jsonb_typeof(candidates) = 'array');

-- Reviewer identity columns: non-blank and length-capped like created_by.
ALTER TABLE authoring_question
    DROP CONSTRAINT IF EXISTS authoring_question_answered_by_check;
ALTER TABLE authoring_question
    ADD CONSTRAINT authoring_question_answered_by_check
        CHECK (answered_by IS NULL OR (btrim(answered_by) <> '' AND char_length(answered_by) <= 256));
ALTER TABLE authoring_proposal
    DROP CONSTRAINT IF EXISTS authoring_proposal_accepted_by_check;
ALTER TABLE authoring_proposal
    ADD CONSTRAINT authoring_proposal_accepted_by_check
        CHECK (accepted_by IS NULL OR (btrim(accepted_by) <> '' AND char_length(accepted_by) <= 256));

-- One row per (session, prompt): a doubt is never duplicated across turns (the prompt is capped at
-- 2000 chars, so the unique key hashes it to stay inside the btree entry limit).
CREATE UNIQUE INDEX IF NOT EXISTS authoring_question_prompt_key
    ON authoring_question (tenant_id, session_id, md5(prompt));

CREATE INDEX IF NOT EXISTS authoring_artifact_leaf_store_idx
    ON authoring_artifact (tenant_id, leaf_store_id) WHERE leaf_store_id IS NOT NULL;
CREATE INDEX IF NOT EXISTS authoring_proposal_job_idx
    ON authoring_proposal (tenant_id, job_id) WHERE job_id IS NOT NULL;

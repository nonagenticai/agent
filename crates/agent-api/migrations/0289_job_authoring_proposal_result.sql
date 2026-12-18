-- 0289 — Job Authoring Assistant: proposal result, turn token, wider target_kind (follow-up to 0287/0288;
-- DESIGN.md §5.4/§5.5).
--
-- 0287 and 0288 are already committed on the lane and may have been applied to persistent local/pre-prod
-- databases, so their checksums stay immutable: every Session 9 column and constraint lives here. 0289 alters
-- 0287/0288's authoring tables, so it applies after them in both fresh (number) order and production
-- (B4-after-main) order — tests/b4/migration_order.rs lists it in B4_HIGH next to 0287/0288.
--
-- - `authoring_proposal.result`: what accepting the proposal produced (`{}` until accepted; e.g.
--   `{"run_id": …, "job_key": …}` for an accepted `journey_draft`), object JSON like `payload`.
-- - `authoring_session.turn_token`: identifies the holder of the single running turn slot (0288's
--   `turn_started_at`); a stale holder can no longer clear or refresh another turn's claim.
-- - `authoring_proposal.target_kind` widens from 100 to 200 characters: a `stage|kind` knowledge seed key can
--   be up to 64 + 1 + 128 = 193 characters (`stage` 1-64, `kind` 1-128, neither with `:`, `|` or whitespace).

ALTER TABLE authoring_proposal
    ADD COLUMN IF NOT EXISTS result jsonb NOT NULL DEFAULT '{}'
        CHECK (jsonb_typeof(result) = 'object');

ALTER TABLE authoring_session
    ADD COLUMN IF NOT EXISTS turn_token uuid;

ALTER TABLE authoring_proposal
    DROP CONSTRAINT IF EXISTS authoring_proposal_target_kind_check;
ALTER TABLE authoring_proposal
    ADD CONSTRAINT authoring_proposal_target_kind_check
        CHECK (char_length(target_kind) <= 200);

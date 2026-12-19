-- 0286 — an approved release that has not been applied may be withdrawn.
--
-- A mistaken approve left an `approved` release waiting forever (and another cut created a second approved row).
-- Withdraw marks it `withdrawn`: nothing applies, waits on or lists it. The state CHECK gains the value; `released_at`
-- is required for every state except `approved` and `withdrawn` (a withdrawn release was never applied); every FK is
-- unchanged. Forward-only.
ALTER TABLE job_release
    DROP CONSTRAINT IF EXISTS job_release_state_check,
    ADD CONSTRAINT job_release_state_check
        CHECK (state IN ('approved', 'current', 'applied_earlier', 'withdrawn')),
    DROP CONSTRAINT IF EXISTS job_release_state_released_check,
    ADD CONSTRAINT job_release_state_released_check
        CHECK (state IN ('approved', 'withdrawn') OR released_at IS NOT NULL);

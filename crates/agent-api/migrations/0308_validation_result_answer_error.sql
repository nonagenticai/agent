-- 0308: validation_result.answer_error — why a cut-validation row has no response (issue #266).
--
-- A question whose answerer call failed (e.g. `timeout`, `unavailable`, `no_knowledge`) used to keep its row
-- silently `pending` with a NULL response, identical to a row never run on this cut. Store the failure code on the
-- row so a person sees why: `answer_error` is only allowed on a pending row with no response and no verdict, and
-- is cleared when a later run grades the question. Forward-only, drift-tolerant; table, RLS and grants unchanged.

ALTER TABLE validation_result ADD COLUMN IF NOT EXISTS answer_error text;

ALTER TABLE validation_result
    DROP CONSTRAINT IF EXISTS validation_result_answer_error_check,
    ADD CONSTRAINT validation_result_answer_error_check
        CHECK (answer_error IS NULL
               OR (verdict = 'pending' AND response IS NULL AND judged_by IS NULL AND judged_at IS NULL
                   AND answer_error ~ '^[a-z][a-z0-9_]{1,60}$'));

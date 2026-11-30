-- 0256 — F-18 (spec 17): the richer gate actions. `job_gate_question.action` (a tenant question's action) and
-- `gate_answer.action` (the verdict log's per-question action) were closed to handover / block / annotate in 0143;
-- offer_human, confirm, redact_warn, fallback and route_hint join them. Forward-only (pre-prod), drift-tolerant
-- (DROP … IF EXISTS + ADD, as 0143).
ALTER TABLE job_gate_question
    DROP CONSTRAINT IF EXISTS job_gate_question_action_check,
    ADD CONSTRAINT job_gate_question_action_check CHECK (action IN (
        'handover', 'block', 'annotate',
        'offer_human', 'confirm', 'redact_warn', 'fallback', 'route_hint'
    ));
ALTER TABLE gate_answer
    DROP CONSTRAINT IF EXISTS gate_answer_action_check,
    ADD CONSTRAINT gate_answer_action_check CHECK (action IS NULL OR action IN (
        'handover', 'block', 'annotate',
        'offer_human', 'confirm', 'redact_warn', 'fallback', 'route_hint'
    ));

-- 0286 — a tenant may edit its own DRAFT/CANARY procedure version in place (J12). The append-only
-- `procedure_history.action` vocabulary gains `update`; forward-only (pre-prod), drift-tolerant.
ALTER TABLE procedure_history
    DROP CONSTRAINT IF EXISTS procedure_history_action_check,
    ADD CONSTRAINT procedure_history_action_check
        CHECK (action IN ('create', 'approve', 'transition', 'update'));

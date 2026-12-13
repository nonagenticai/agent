-- 0268 — a write operation may declare the sent inputs its verify_read must return unchanged (`verify_echo`): each
-- must come back from the read with the value that was sent (write verification). Empty = no change to today's
-- behaviour. Forward-only, the 0243 `input_types` precedent.
ALTER TABLE connector_template_op
    ADD COLUMN verify_echo jsonb NOT NULL DEFAULT '[]' CHECK (jsonb_typeof(verify_echo) = 'array');
ALTER TABLE tenant_connector_template_op
    ADD COLUMN verify_echo jsonb NOT NULL DEFAULT '[]' CHECK (jsonb_typeof(verify_echo) = 'array');

-- 0268 — a template operation may declare the request fields a scoped read must see echoed back unchanged
-- (`["<canonical input>"]`, E1 scope-echo): the runtime compares each sent value with the extracted response value
-- and discards a result whose echo is missing or differs. Forward-only.
ALTER TABLE connector_template_op
    ADD COLUMN scope_echo jsonb NOT NULL DEFAULT '[]' CHECK (jsonb_typeof(scope_echo) = 'array');

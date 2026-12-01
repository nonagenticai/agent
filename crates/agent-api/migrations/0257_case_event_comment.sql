-- 0257 — `case.comment` runs natively on the agent's own case store (K49): the case timeline gains the `comment`
-- kind — an internal agent note on the case, never a customer-visible reply (a reply is `reply`). Forward-only and
-- drift-tolerant: the CHECK is dropped by name and re-added with the extended list, so a re-run converges.
ALTER TABLE case_event DROP CONSTRAINT IF EXISTS case_event_kind_check;
ALTER TABLE case_event ADD CONSTRAINT case_event_kind_check CHECK (kind IN (
    'message', 'gate', 'qualified', 'knowledge', 'operation', 'state', 'reply', 'alert', 'comment'
));

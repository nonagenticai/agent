-- 0310 — connector_bindings account uniqueness for Telegram worker bindings (issue #275). Forward-only.
--
-- 0120's `connector_bindings_account` UNIQUE (kind, side, external_id) assumed one account = one binding. A Telegram
-- bot is a worker target that may serve several jobs in one forum supergroup (one topic per handover; the thread's
-- stored binding id resolves the job), so the same bot id is bound once per job with the same `settings.chat_id`.
-- Every other binding keeps the account uniqueness as a partial unique index (the same 23505 the API answers as 409
-- `binding_unavailable`); a Telegram worker binding is unique per (tenant, job, bot id, chat id).
ALTER TABLE connector_bindings DROP CONSTRAINT IF EXISTS connector_bindings_account;
DROP INDEX IF EXISTS connector_bindings_account_uniq;
CREATE UNIQUE INDEX connector_bindings_account_uniq
    ON connector_bindings (kind, side, external_id)
    WHERE NOT (kind = 'telegram' AND side = 'worker');
DROP INDEX IF EXISTS connector_bindings_tg_worker_account_uniq;
CREATE UNIQUE INDEX connector_bindings_tg_worker_account_uniq
    ON connector_bindings (tenant_id, job_id, kind, side, external_id, (settings->>'chat_id'))
    WHERE kind = 'telegram' AND side = 'worker';

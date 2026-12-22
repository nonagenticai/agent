-- 0302 — post-cutover contract drop for the legacy provider and slot tables (issue #198; follows #196 / 0300).
--
-- `0300_tenant_service_endpoint.sql` was expand-only: it backfilled `tenant_service_endpoint` from the legacy
-- provider/slot tables and kept those tables "drained in a later contract step". This migration removes the
-- legacy state after the BYO service registry is live on all pods:
--
--   * `llm_provider` and `llm_use_binding` (0050) — copied by 0300 for every bound use; its sealed key keeps the
--     legacy `<tenant>:llm_key:<provider id>` AAD scope. Bindings without a provider are unbound.
--   * `provider_slot` and `provider_slot_secret` (0051/0057) — 0300 copied configured tenant-owned slots; the
--     deployment-default slot (`source = 'default'`) and unconfigured slots were intentionally not tenant
--     registrations (BYO has no platform fallback).
--   * `provider_slot_remote` (0051) — the push/observation baseline survives as `tenant_service_slot_state`. The copy
--     keeps pushed version/fingerprint, observed capability, and the exact sealed key + AAD identity that was
--     pushed, so later endpoint token rotation cannot lose the key strata still holds. The reconciler keeps writing
--     observations there and the sender records each successful push.
--
-- Backfilled endpoint rows keep the exact legacy AAD scopes 0300 wrote (`<tenant>:llm_key:<provider id>` and
-- `<tenant>:slot_key:<slot secret id>`) in `tenant_service_endpoint.token_aad`. `tenant_service_endpoint.version`
-- is added here: working slot versions shape `provider_ref` (`slot_version`); backfilled slot rows take the old
-- `provider_slot.version`.
--
-- Pending `connections_put` payloads and historical `result.withheld` entries carried old `provider_slot_secret.id`
-- values in `key_ref`. A legacy id is remapped only to a surviving endpoint of the same service whose sealed token
-- is that legacy secret's exact sealed bytes (so a rotated/cleared/shared-service token is never sent by mistake);
-- already-canonical endpoint ids are left untouched and anything unmatched becomes null (the sender omits
-- `api_key`).
--
-- Obsolete mutable design rows for the retired `llm_use` / `provider_slot` kinds are deleted from `draft_ledger`
-- and `release_bundled_draft`. Immutable historical snapshots/baselines (and `published_change`) are left intact;
-- the design read paths skip retired kinds tolerantly.
--
-- Unbackfilled rows: a configured tenant slot or bound LLM binding with no `tenant_service_endpoint` row cannot be
-- classified safely at this point. Post-cutover service deletion leaves no tombstone, audit row or history (and
-- non-slot services enqueue no outbox row), so the same shape is produced by an intentional delete and by a genuine
-- pre-cutover/rolling-deploy row that 0300 did not backfill. Rather than drop either silently, this migration copies
-- every such row (with its legacy key/provider payload) into the owner-only, non-runtime recovery tables
-- `legacy_unbackfilled_provider_slot_recovery` and `legacy_unbackfilled_llm_use_recovery` before dropping the legacy
-- tables; tenant erasure removes them with the tenant. An operator inspects them with the migration/owner
-- connection; the inspect, restore and cleanup procedure is `docs/runbooks/0302-legacy-recovery-tables.md`.
-- Cleared/replaced tokens, deployment-default/unconfigured slots, unbound providers and orphan secrets are
-- reported as NOTICE only. The only blocking invariant is AAD data loss: where the endpoint still carries the
-- legacy sealed value, its `token_aad` must still be the legacy scope or the token would stop opening.
-- `agent_credential_kek_counts()` counts the surviving endpoint tokens; `agent_tenant_tables()` names surviving
-- tenant tables (including the slot state and recovery tables) for erasure.

-- Surviving slot push/observation baseline (successor of provider_slot_remote).
CREATE TABLE IF NOT EXISTS tenant_service_slot_state (
    tenant_id          uuid NOT NULL DEFAULT app_current_tenant(),
    slot               text NOT NULL,
    pushed_version     integer NOT NULL DEFAULT 0,
    pushed_fpr         text NOT NULL DEFAULT 'none',
    pushed_at          timestamptz,
    pushed_release     text,
    pushed_key_ref     uuid,
    pushed_key_sealed  text,
    pushed_key_aad     text,
    observed_fpr       text,
    observed           jsonb,
    observed_at        timestamptz,
    PRIMARY KEY (tenant_id, slot)
);
ALTER TABLE tenant_service_slot_state
    DROP CONSTRAINT IF EXISTS tenant_service_slot_state_tenant,
    ADD CONSTRAINT tenant_service_slot_state_tenant FOREIGN KEY (tenant_id) REFERENCES tenants (id),
    DROP CONSTRAINT IF EXISTS tenant_service_slot_state_slot_check,
    ADD CONSTRAINT tenant_service_slot_state_slot_check
        CHECK (slot IN ('embed', 'rerank', 'chat', 'ocr', 'vision', 'transcribe')),
    DROP CONSTRAINT IF EXISTS tenant_service_slot_state_version_check,
    ADD CONSTRAINT tenant_service_slot_state_version_check CHECK (pushed_version >= 0),
    DROP CONSTRAINT IF EXISTS tenant_service_slot_state_observed_check,
    ADD CONSTRAINT tenant_service_slot_state_observed_check CHECK (
        (observed_fpr IS NULL) = (observed_at IS NULL)
        AND (observed IS NULL OR jsonb_typeof(observed) = 'object')),
    DROP CONSTRAINT IF EXISTS tenant_service_slot_state_key_check,
    ADD CONSTRAINT tenant_service_slot_state_key_check CHECK (
        (pushed_key_sealed IS NULL) = (pushed_key_aad IS NULL)
        AND (pushed_key_sealed IS NULL OR pushed_key_sealed LIKE 'v2:%'));
ALTER TABLE tenant_service_slot_state ENABLE ROW LEVEL SECURITY;
DROP POLICY IF EXISTS tenant_isolation ON tenant_service_slot_state;
CREATE POLICY tenant_isolation ON tenant_service_slot_state FOR ALL
    USING (tenant_id = app_current_tenant()) WITH CHECK (tenant_id = app_current_tenant());
REVOKE ALL ON tenant_service_slot_state FROM PUBLIC, agent_app, agent_runtime;
GRANT SELECT, INSERT, UPDATE, DELETE ON tenant_service_slot_state TO agent_app;

-- Owner-only recovery of configured tenant slots / bound LLM bindings that have no endpoint row when the
-- contract drop runs. No runtime role may read these tables; tenant erasure still removes their rows.
CREATE TABLE IF NOT EXISTS legacy_unbackfilled_provider_slot_recovery (
    tenant_id     uuid NOT NULL,
    slot          text NOT NULL,
    slot_data     jsonb NOT NULL,
    secret_id     uuid,
    secret_data   jsonb,
    recovered_at  timestamptz NOT NULL DEFAULT clock_timestamp(),
    PRIMARY KEY (tenant_id, slot),
    CONSTRAINT legacy_unbackfilled_provider_slot_recovery_tenant
        FOREIGN KEY (tenant_id) REFERENCES tenants (id),
    CONSTRAINT legacy_unbackfilled_provider_slot_recovery_data_check
        CHECK (jsonb_typeof(slot_data) = 'object' AND (secret_data IS NULL OR jsonb_typeof(secret_data) = 'object'))
);
ALTER TABLE legacy_unbackfilled_provider_slot_recovery ENABLE ROW LEVEL SECURITY;
REVOKE ALL ON legacy_unbackfilled_provider_slot_recovery FROM PUBLIC, agent_app, agent_platform, agent_runtime;

CREATE TABLE IF NOT EXISTS legacy_unbackfilled_llm_use_recovery (
    tenant_id     uuid NOT NULL,
    "use"         text NOT NULL,
    binding_data  jsonb NOT NULL,
    provider_id   uuid,
    provider_data jsonb,
    recovered_at  timestamptz NOT NULL DEFAULT clock_timestamp(),
    PRIMARY KEY (tenant_id, "use"),
    CONSTRAINT legacy_unbackfilled_llm_use_recovery_tenant
        FOREIGN KEY (tenant_id) REFERENCES tenants (id),
    CONSTRAINT legacy_unbackfilled_llm_use_recovery_data_check
        CHECK (jsonb_typeof(binding_data) = 'object' AND (provider_data IS NULL OR jsonb_typeof(provider_data) = 'object'))
);
ALTER TABLE legacy_unbackfilled_llm_use_recovery ENABLE ROW LEVEL SECURITY;
REVOKE ALL ON legacy_unbackfilled_llm_use_recovery FROM PUBLIC, agent_app, agent_platform, agent_runtime;

-- Working-row version on the surviving endpoint registry (provider_ref's slot_version).
ALTER TABLE tenant_service_endpoint
    ADD COLUMN IF NOT EXISTS version integer NOT NULL DEFAULT 1;
ALTER TABLE tenant_service_endpoint
    DROP CONSTRAINT IF EXISTS tenant_service_endpoint_version_check,
    ADD CONSTRAINT tenant_service_endpoint_version_check CHECK (version >= 1);
UPDATE tenant_service_endpoint e
   SET version = GREATEST(s.version, 1)
  FROM provider_slot s
 WHERE s.tenant_id = e.tenant_id
   AND s.configured AND s.source = 'tenant'
   AND e.service = CASE s.slot
         WHEN 'embed' THEN 'embedding'
         WHEN 'rerank' THEN 'reranker'
         WHEN 'chat' THEN 'llm_medium'
         WHEN 'ocr' THEN 'ocr'
         WHEN 'vision' THEN 'vlm'
         WHEN 'transcribe' THEN 'asr'
       END;

-- Copy the legacy push/observation baseline before dropping provider_slot_remote. Keep the old sealed slot key and
-- its exact legacy AAD when the old pushed_key_ref names a provider_slot_secret row; map the informational
-- key_ref to the surviving endpoint row when its sealed token is that same key.
INSERT INTO tenant_service_slot_state (
    tenant_id, slot, pushed_version, pushed_fpr, pushed_at, pushed_release,
    pushed_key_ref, pushed_key_sealed, pushed_key_aad, observed_fpr, observed, observed_at)
SELECT
    r.tenant_id,
    r.slot,
    r.pushed_version,
    r.pushed_fpr,
    r.pushed_at,
    r.pushed_release,
    e.id,
    k.key_sealed,
    CASE WHEN k.id IS NOT NULL
         THEN r.tenant_id::text || ':slot_key:' || k.id::text
         ELSE NULL END,
    r.observed_fpr,
    r.observed,
    r.observed_at
FROM provider_slot_remote r
LEFT JOIN provider_slot_secret k
  ON k.tenant_id = r.tenant_id AND k.id = r.pushed_key_ref
LEFT JOIN tenant_service_endpoint e
  ON e.tenant_id = r.tenant_id
 AND k.id IS NOT NULL
 AND e.token_sealed = k.key_sealed
 AND e.service = CASE r.slot
       WHEN 'embed' THEN 'embedding'
       WHEN 'rerank' THEN 'reranker'
       WHEN 'chat' THEN 'llm_medium'
       WHEN 'ocr' THEN 'ocr'
       WHEN 'vision' THEN 'vlm'
       WHEN 'transcribe' THEN 'asr'
     END
ON CONFLICT (tenant_id, slot) DO NOTHING;

-- Preserve every configured tenant slot or bound LLM binding with no surviving endpoint row before the drop.
-- No runtime write/delete/audit proves whether a missing endpoint was an intentional post-cutover service delete
-- or a legacy row 0300 did not backfill, so both are preserved owner-only instead of dropped.
INSERT INTO legacy_unbackfilled_provider_slot_recovery
    (tenant_id, slot, slot_data, secret_id, secret_data)
SELECT s.tenant_id, s.slot, to_jsonb(s), s.secret_id, to_jsonb(k)
  FROM provider_slot s
  LEFT JOIN provider_slot_secret k
    ON k.tenant_id = s.tenant_id AND k.id = s.secret_id
 WHERE s.configured AND s.source = 'tenant'
   AND NOT EXISTS (
       SELECT 1 FROM tenant_service_endpoint e
        WHERE e.tenant_id = s.tenant_id
          AND e.service = CASE s.slot
                WHEN 'embed' THEN 'embedding'
                WHEN 'rerank' THEN 'reranker'
                WHEN 'chat' THEN 'llm_medium'
                WHEN 'ocr' THEN 'ocr'
                WHEN 'vision' THEN 'vlm'
                WHEN 'transcribe' THEN 'asr'
              END)
ON CONFLICT (tenant_id, slot) DO NOTHING;

INSERT INTO legacy_unbackfilled_llm_use_recovery
    (tenant_id, "use", binding_data, provider_id, provider_data)
SELECT b.tenant_id, b."use", to_jsonb(b), b.provider_id, to_jsonb(p)
  FROM llm_use_binding b
  LEFT JOIN llm_provider p
    ON p.tenant_id = b.tenant_id AND p.id = b.provider_id
 WHERE b.provider_id IS NOT NULL
   AND NOT EXISTS (
       SELECT 1 FROM tenant_service_endpoint e
        WHERE e.tenant_id = b.tenant_id
          AND e.service = CASE b."use"
                WHEN 'qualify' THEN 'llm_small'
                WHEN 'generator' THEN 'llm_medium'
                WHEN 'gates' THEN 'decision_model'
                WHEN 'asr' THEN 'asr'
                WHEN 'tts' THEN 'tts'
              END)
ON CONFLICT (tenant_id, "use") DO NOTHING;

-- Remap legacy provider_slot_secret key_ref values in pending payloads and historical withheld results.
DO $$
DECLARE
    r record;
    item jsonb;
    mapped uuid;
    entries jsonb;
BEGIN
    FOR r IN
        SELECT id, tenant_id, payload FROM provision_outbox
         WHERE jsonb_typeof(payload -> 'slots') = 'array'
    LOOP
        entries := '[]'::jsonb;
        FOR item IN SELECT value FROM jsonb_array_elements(r.payload -> 'slots')
        LOOP
            IF item ? 'key_ref'
               AND (item ->> 'key_ref') ~ '^[0-9a-fA-F]{8}-[0-9a-fA-F]{4}-[0-9a-fA-F]{4}-[0-9a-fA-F]{4}-[0-9a-fA-F]{12}$'
               AND NOT EXISTS (
                   SELECT 1 FROM tenant_service_endpoint e
                    WHERE e.tenant_id = r.tenant_id
                      AND e.id = (item ->> 'key_ref')::uuid)
            THEN
                -- An already-canonical endpoint id is left alone. A legacy provider_slot_secret id maps only
                -- to the same service's endpoint carrying that exact sealed token; rotated/cleared/shared
                -- service tokens stay unmatched and become null (omit `api_key`).
                mapped := NULL;
                SELECT e.id INTO mapped
                  FROM provider_slot_secret k
                  JOIN tenant_service_endpoint e
                    ON e.tenant_id = k.tenant_id
                   AND e.token_sealed = k.key_sealed
                   AND e.service = CASE item ->> 'slot'
                         WHEN 'embed' THEN 'embedding'
                         WHEN 'rerank' THEN 'reranker'
                         WHEN 'chat' THEN 'llm_medium'
                         WHEN 'ocr' THEN 'ocr'
                         WHEN 'vision' THEN 'vlm'
                         WHEN 'transcribe' THEN 'asr'
                       END
                 WHERE k.tenant_id = r.tenant_id
                   AND k.id = (item ->> 'key_ref')::uuid
                 LIMIT 1;
                IF mapped IS NOT NULL THEN
                    item := jsonb_set(item, '{key_ref}', to_jsonb(mapped));
                ELSE
                    item := jsonb_set(item, '{key_ref}', 'null'::jsonb);
                END IF;
            END IF;
            entries := entries || jsonb_build_array(item);
        END LOOP;
        UPDATE provision_outbox
           SET payload = jsonb_set(r.payload, '{slots}', entries)
         WHERE id = r.id
           AND r.payload -> 'slots' IS DISTINCT FROM entries;
    END LOOP;

    FOR r IN
        SELECT id, tenant_id, result FROM provision_outbox
         WHERE jsonb_typeof(result -> 'withheld') = 'array'
    LOOP
        entries := '[]'::jsonb;
        FOR item IN SELECT value FROM jsonb_array_elements(r.result -> 'withheld')
        LOOP
            IF item ? 'key_ref'
               AND (item ->> 'key_ref') ~ '^[0-9a-fA-F]{8}-[0-9a-fA-F]{4}-[0-9a-fA-F]{4}-[0-9a-fA-F]{4}-[0-9a-fA-F]{12}$'
               AND NOT EXISTS (
                   SELECT 1 FROM tenant_service_endpoint e
                    WHERE e.tenant_id = r.tenant_id
                      AND e.id = (item ->> 'key_ref')::uuid)
            THEN
                mapped := NULL;
                SELECT e.id INTO mapped
                  FROM provider_slot_secret k
                  JOIN tenant_service_endpoint e
                    ON e.tenant_id = k.tenant_id
                   AND e.token_sealed = k.key_sealed
                   AND e.service = CASE item ->> 'slot'
                         WHEN 'embed' THEN 'embedding'
                         WHEN 'rerank' THEN 'reranker'
                         WHEN 'chat' THEN 'llm_medium'
                         WHEN 'ocr' THEN 'ocr'
                         WHEN 'vision' THEN 'vlm'
                         WHEN 'transcribe' THEN 'asr'
                       END
                 WHERE k.tenant_id = r.tenant_id
                   AND k.id = (item ->> 'key_ref')::uuid
                 LIMIT 1;
                IF mapped IS NOT NULL THEN
                    item := jsonb_set(item, '{key_ref}', to_jsonb(mapped));
                ELSE
                    item := jsonb_set(item, '{key_ref}', 'null'::jsonb);
                END IF;
            END IF;
            entries := entries || jsonb_build_array(item);
        END LOOP;
        UPDATE provision_outbox
           SET result = jsonb_set(r.result, '{withheld}', entries)
         WHERE id = r.id
           AND r.result -> 'withheld' IS DISTINCT FROM entries;
    END LOOP;
END $$;

-- Retired design kinds: drop only obsolete mutable draft rows; immutable snapshots/baselines stay readable.
DELETE FROM draft_ledger WHERE kind IN ('llm_use', 'provider_slot');
DELETE FROM release_bundled_draft WHERE kind IN ('llm_use', 'provider_slot');

DO $$
DECLARE
    n bigint;
BEGIN
    -- The one blocking invariant: where the surviving endpoint still carries the legacy sealed value, it must still
    -- carry the matching legacy AAD scope or the token would become unreadable after the drop.
    SELECT count(*) INTO n
      FROM provider_slot s
      JOIN provider_slot_secret k
        ON k.tenant_id = s.tenant_id AND k.id = s.secret_id
      JOIN tenant_service_endpoint e
        ON e.tenant_id = s.tenant_id
       AND e.service = CASE s.slot
             WHEN 'embed' THEN 'embedding'
             WHEN 'rerank' THEN 'reranker'
             WHEN 'chat' THEN 'llm_medium'
             WHEN 'ocr' THEN 'ocr'
             WHEN 'vision' THEN 'vlm'
             WHEN 'transcribe' THEN 'asr'
           END
     WHERE s.configured
       AND s.source = 'tenant'
       AND e.token_sealed = k.key_sealed
       AND e.token_aad IS DISTINCT FROM (s.tenant_id::text || ':slot_key:' || k.id::text);
    IF n > 0 THEN
        RAISE EXCEPTION 'legacy_token_aad_mismatch: % backfilled provider_slot token(s) lost their legacy token_aad scope', n;
    END IF;

    SELECT count(*) INTO n
      FROM llm_use_binding b
      JOIN llm_provider p ON p.tenant_id = b.tenant_id AND p.id = b.provider_id
      JOIN tenant_service_endpoint e
        ON e.tenant_id = b.tenant_id
       AND e.service = CASE b."use"
             WHEN 'qualify' THEN 'llm_small'
             WHEN 'generator' THEN 'llm_medium'
             WHEN 'gates' THEN 'decision_model'
             WHEN 'asr' THEN 'asr'
             WHEN 'tts' THEN 'tts'
           END
     WHERE b.provider_id IS NOT NULL
       AND p.secret_sealed IS NOT NULL
       AND e.token_sealed = p.secret_sealed
       AND e.token_aad IS DISTINCT FROM (b.tenant_id::text || ':llm_key:' || p.id::text);
    IF n > 0 THEN
        RAISE EXCEPTION 'legacy_token_aad_mismatch: % backfilled llm_use_binding token(s) lost their legacy token_aad scope', n;
    END IF;

    -- Verify every configured tenant slot / bound LLM binding without an endpoint row was preserved above.
    SELECT count(*) INTO n
      FROM provider_slot s
     WHERE s.configured AND s.source = 'tenant'
       AND NOT EXISTS (
           SELECT 1 FROM tenant_service_endpoint e
            WHERE e.tenant_id = s.tenant_id
              AND e.service = CASE s.slot
                    WHEN 'embed' THEN 'embedding'
                    WHEN 'rerank' THEN 'reranker'
                    WHEN 'chat' THEN 'llm_medium'
                    WHEN 'ocr' THEN 'ocr'
                    WHEN 'vision' THEN 'vlm'
                    WHEN 'transcribe' THEN 'asr'
                  END)
       AND NOT EXISTS (
           SELECT 1 FROM legacy_unbackfilled_provider_slot_recovery r
            WHERE r.tenant_id = s.tenant_id AND r.slot = s.slot);
    IF n > 0 THEN
        RAISE EXCEPTION 'legacy_unbackfilled_recovery_incomplete: % provider_slot row(s) were not preserved', n;
    END IF;
    SELECT count(*) INTO n
      FROM llm_use_binding b
     WHERE b.provider_id IS NOT NULL
       AND NOT EXISTS (
           SELECT 1 FROM tenant_service_endpoint e
            WHERE e.tenant_id = b.tenant_id
              AND e.service = CASE b."use"
                    WHEN 'qualify' THEN 'llm_small'
                    WHEN 'generator' THEN 'llm_medium'
                    WHEN 'gates' THEN 'decision_model'
                    WHEN 'asr' THEN 'asr'
                    WHEN 'tts' THEN 'tts'
                  END)
       AND NOT EXISTS (
           SELECT 1 FROM legacy_unbackfilled_llm_use_recovery r
            WHERE r.tenant_id = b.tenant_id AND r."use" = b."use");
    IF n > 0 THEN
        RAISE EXCEPTION 'legacy_unbackfilled_recovery_incomplete: % llm_use_binding row(s) were not preserved', n;
    END IF;

    -- Legitimate post-cutover state and intentional exclusions: report only, never block the drop.
    SELECT count(*) INTO n FROM legacy_unbackfilled_provider_slot_recovery;
    IF n > 0 THEN
        RAISE NOTICE '0302: % configured tenant provider_slot row(s) without a surviving endpoint were preserved in legacy_unbackfilled_provider_slot_recovery', n;
    END IF;
    SELECT count(*) INTO n
      FROM provider_slot s
      JOIN tenant_service_endpoint e
        ON e.tenant_id = s.tenant_id
       AND e.service = CASE s.slot
             WHEN 'embed' THEN 'embedding'
             WHEN 'rerank' THEN 'reranker'
             WHEN 'chat' THEN 'llm_medium'
             WHEN 'ocr' THEN 'ocr'
             WHEN 'vision' THEN 'vlm'
             WHEN 'transcribe' THEN 'asr'
           END
     WHERE s.configured AND s.source = 'tenant'
       AND s.secret_id IS NOT NULL
       AND (e.token_sealed IS NULL OR e.token_sealed <> (SELECT k.key_sealed FROM provider_slot_secret k WHERE k.tenant_id = s.tenant_id AND k.id = s.secret_id));
    IF n > 0 THEN
        RAISE NOTICE '0302: % provider_slot row(s) have a cleared or replaced endpoint token; legacy key metadata is stale', n;
    END IF;
    SELECT count(*) INTO n FROM provider_slot WHERE configured AND source = 'default';
    IF n > 0 THEN
        RAISE NOTICE '0302: % deployment-default provider_slot row(s) are intentionally not tenant registrations (BYO has no default fallback)', n;
    END IF;
    SELECT count(*) INTO n FROM provider_slot WHERE NOT configured;
    IF n > 0 THEN
        RAISE NOTICE '0302: % unconfigured provider_slot row(s) carry no tenant configuration', n;
    END IF;
    SELECT count(*) INTO n FROM legacy_unbackfilled_llm_use_recovery;
    IF n > 0 THEN
        RAISE NOTICE '0302: % bound llm_use_binding row(s) without a surviving endpoint were preserved in legacy_unbackfilled_llm_use_recovery', n;
    END IF;
    SELECT count(*) INTO n
      FROM llm_use_binding b
      JOIN llm_provider p ON p.tenant_id = b.tenant_id AND p.id = b.provider_id
      JOIN tenant_service_endpoint e
        ON e.tenant_id = b.tenant_id
       AND e.service = CASE b."use"
             WHEN 'qualify' THEN 'llm_small'
             WHEN 'generator' THEN 'llm_medium'
             WHEN 'gates' THEN 'decision_model'
             WHEN 'asr' THEN 'asr'
             WHEN 'tts' THEN 'tts'
           END
     WHERE b.provider_id IS NOT NULL
       AND p.secret_sealed IS NOT NULL
       AND (e.token_sealed IS NULL OR e.token_sealed <> p.secret_sealed);
    IF n > 0 THEN
        RAISE NOTICE '0302: % bound llm_provider row(s) have a cleared or replaced endpoint token; legacy key metadata is stale', n;
    END IF;
    SELECT count(*) INTO n
      FROM llm_provider p
     WHERE NOT EXISTS (
           SELECT 1 FROM llm_use_binding b
            WHERE b.tenant_id = p.tenant_id AND b.provider_id = p.id);
    IF n > 0 THEN
        RAISE NOTICE '0302: % unbound legacy llm_provider row(s) have no canonical tenant-services v1 registration', n;
    END IF;
    SELECT count(*) INTO n
      FROM provider_slot_secret k
     WHERE NOT EXISTS (
           SELECT 1 FROM provider_slot s
            WHERE s.tenant_id = k.tenant_id AND s.secret_id = k.id
              AND s.configured AND s.source = 'tenant');
    IF n > 0 THEN
        RAISE NOTICE '0302: % legacy provider_slot_secret row(s) are not referenced by a configured tenant slot and are dropped', n;
    END IF;
    SELECT count(*) INTO n
      FROM llm_use_binding b
     WHERE b.provider_id IS NOT NULL
       AND NOT EXISTS (
           SELECT 1 FROM llm_provider p
            WHERE p.tenant_id = b.tenant_id AND p.id = b.provider_id);
    IF n > 0 THEN
        RAISE NOTICE '0302: % dangling llm_use_binding row(s) name no provider; preserved in legacy_unbackfilled_llm_use_recovery where they had no endpoint', n;
    END IF;
    SELECT count(*) INTO n FROM tenant_service_slot_state;
    IF n > 0 THEN
        RAISE NOTICE '0302: % provider_slot_remote row(s) migrated to tenant_service_slot_state', n;
    END IF;
END $$;

-- KEK rotation counts: the ProviderSecret keyring now seals tenant_service_endpoint tokens (and source
-- credentials), not the dropped provider/slot tables.
CREATE OR REPLACE FUNCTION agent_credential_kek_counts()
    RETURNS TABLE (purpose text, kid text, sealed bigint)
    LANGUAGE sql STABLE SECURITY DEFINER
    SET search_path = pg_catalog, public, pg_temp
    AS $$
        SELECT 'tenant_data'::text, k.kek_id, count(*)
          FROM tenant_data_key k
         WHERE k.wrapped_dek IS NOT NULL
           AND k.kek_id IS NOT NULL
         GROUP BY k.kek_id
        UNION ALL
        SELECT 'service_token'::text, split_part(e.token_sealed, ':', 2), count(*)
          FROM tenant_service_endpoint e
         WHERE e.token_sealed LIKE 'v2:%'
           AND split_part(e.token_sealed, ':', 2) ~ '^[A-Za-z0-9_-]{1,32}$'
         GROUP BY 2
        UNION ALL
        SELECT 'source_cred'::text, split_part(o.credentials_sealed, ':', 2), count(*)
          FROM source o
         WHERE o.credentials_sealed LIKE 'v2:%'
           AND split_part(o.credentials_sealed, ':', 2) ~ '^[A-Za-z0-9_-]{1,32}$'
         GROUP BY 2
    $$;
REVOKE ALL ON FUNCTION agent_credential_kek_counts() FROM PUBLIC;
GRANT EXECUTE ON FUNCTION agent_credential_kek_counts() TO agent_platform;

-- Erasure names surviving tenant tables only.
CREATE OR REPLACE FUNCTION agent_tenant_tables() RETURNS text[]
LANGUAGE sql IMMUTABLE
SET search_path = public, pg_temp
AS $$
    SELECT ARRAY[
    'agent_case_seq', 'agent_handover_events', 'agent_handover_feedback', 'agent_handover_items_owned',
    'agent_handover_seq', 'answer_feedback', 'answer_grounding', 'audit_event', 'business_rule',
    'business_rule_history', 'case_csat', 'case_event', 'channel_conversation_refs',
    'channel_webhook_status', 'connector_contract_result', 'connector_credential', 'connector_sample',
    'connector_oauth_state', 'connector_webhook_subscription',
    'conversation_attachment', 'conversation_attachment_tombstone', 'conversation_attachment_upload_intent',
    'conversation_control', 'conversation_state', 'discovery_cluster', 'discovery_decision',
    'discovery_observation', 'discovery_row', 'discovery_weight', 'draft_ledger', 'draft_test_run',
    'erp_party', 'erp_offering', 'erp_order', 'erp_delivery', 'erp_delivery_problem', 'erp_payment',
    'erp_contract', 'erp_document',
    'field_mapping_override', 'gate_answer', 'generator_cost_line', 'generator_item', 'generator_stage',
    'generator_step', 'handover_policy', 'interaction_deliveries', 'job_agent_role_setting', 'job_api_keys',
    'job_embedding_pin', 'job_gate_option_refinement', 'job_gate_question', 'job_gate_question_setting',
    'job_gate_rule_refinement', 'job_iam_attachment', 'job_knowledge_kind', 'job_operation',
    'job_overlay_row', 'job_routing', 'job_setting_override', 'job_staff', 'job_target',
    'job_target_history', 'job_tool_policy', 'knowledge_upload', 'licence_reissue', 'licence_revocation',
    'licence_work_backoff', 'mcp_task_answers', 'member_invites',
    'member_session', 'member_view_as', 'metering_outbox', 'model_change_job',
    'onboarding_questionnaire', 'ontology_entity', 'ontology_entity_refinement', 'ontology_relation',
    'operation_call_check', 'operation_route', 'party_identity', 'platform_pack', 'platform_pack_leaf',
    'procedure_history', 'procedure_version', 'provision_outbox',
    'provision_state', 'published_change', 'release_baseline', 'release_bundled_draft', 'release_conflict',
    'release_cut', 'release_pack_leaf', 'release_rollback', 'release_snapshot', 'shadow_mode', 'source_run',
    'store_generation', 'subject_state', 'super_admin_active', 'super_admin_view_as', 'support_canned_reply',
    'support_routing', 'support_routing_member', 'template_upgrade_request', 'tenant_app_licence',
    'tenant_calendar', 'tenant_connector_template_op', 'tenant_data_key', 'tenant_licence_verdict',
    'tenant_mcp_binding', 'tenant_offboard', 'legacy_unbackfilled_llm_use_recovery', 'legacy_unbackfilled_provider_slot_recovery',
    'tenant_service_endpoint', 'tenant_service_slot_state', 'test_case',
    'toolset_narrowing', 'usage_daily', 'usage_rollup_daily', 'validation_cut_run', 'validation_grid_run',
    'validation_result', 'web_chat_session', 'agent_handover_items', 'conversation_message',
    'discovery_import', 'gate_evaluation', 'generator_run', 'iam_procedure', 'mcp_tasks', 'users',
    'usage_event', 'model_change', 'operation_call', 'connector_instance',
    'source', 'tenant_connector_template', 'validation_question', 'connector_bindings', 'conversation',
    'agent_case', 'knowledge_store', 'authoring_turn', 'authoring_question', 'authoring_artifact',
    'authoring_proposal', 'authoring_session', 'authoring_recommendation', 'job_release', 'party', 'jobs',
    'conversation_surface', 'poppy_client_tenants', 'poppy_conversation', 'poppy_event', 'poppy_feedback',
    'poppy_request', 'poppy_sessions', 'conversation_export_target', 'conversation_export_outbox'
    ]
$$;
REVOKE ALL ON FUNCTION agent_tenant_tables() FROM PUBLIC;
GRANT EXECUTE ON FUNCTION agent_tenant_tables() TO agent_platform;

-- Drop the legacy RLS policies, then the tables (their grants and indexes go with them, and provider_slot's FK
-- to provider_slot_secret disappears before the key table). Forward-only: no compatibility views remain.
DROP POLICY IF EXISTS tenant_isolation ON provider_slot_remote;
DROP POLICY IF EXISTS tenant_isolation ON provider_slot_secret;
DROP POLICY IF EXISTS tenant_isolation ON provider_slot;
DROP POLICY IF EXISTS tenant_isolation ON llm_use_binding;
DROP POLICY IF EXISTS tenant_isolation ON llm_provider;

DROP TABLE IF EXISTS provider_slot;
DROP TABLE IF EXISTS provider_slot_remote;
DROP TABLE IF EXISTS provider_slot_secret;
DROP TABLE IF EXISTS llm_use_binding;
DROP TABLE IF EXISTS llm_provider;

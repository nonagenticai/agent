-- 0254 — credential-key (KEK) rotation status for P20 (spec 17 F-37): how many stored values each key id still seals.
--
-- The TenantData keyring wraps the per-tenant DEKs in `tenant_data_key` (no table grant: reached through the 0093
-- definer functions) and the ProviderSecret keyring seals `llm_provider.secret_sealed`,
-- `provider_slot_secret.key_sealed` and `source.credentials_sealed`. A rotation adds a kid, moves `*_KEY_CURRENT`
-- and re-wraps; until every value names the current kid, an old kid cannot leave the SOPS key set.
--
-- This function exposes ONLY the kid already written beside or inside each value and a count — never a value and
-- never key material. Definer because the DEK table has no grant and the provider tables are RLS-scoped per tenant.
CREATE FUNCTION agent_credential_kek_counts()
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
        SELECT 'llm_key'::text, split_part(p.secret_sealed, ':', 2), count(*)
          FROM llm_provider p
         WHERE p.secret_sealed LIKE 'v2:%'
           AND split_part(p.secret_sealed, ':', 2) ~ '^[A-Za-z0-9_-]{1,32}$'
         GROUP BY 2
        UNION ALL
        SELECT 'slot_key'::text, split_part(s.key_sealed, ':', 2), count(*)
          FROM provider_slot_secret s
         WHERE s.key_sealed LIKE 'v2:%'
           AND split_part(s.key_sealed, ':', 2) ~ '^[A-Za-z0-9_-]{1,32}$'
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

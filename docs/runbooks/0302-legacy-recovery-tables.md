# 0302 legacy provider/slot recovery tables — inspect, restore, clean up

Migration `0302_drop_legacy_provider_tables.sql` copies configured tenant `provider_slot` rows and bound
`llm_use_binding` rows that have **no surviving `tenant_service_endpoint` row** into two owner-only
recovery tables before dropping the legacy provider/slot tables:

- `legacy_unbackfilled_provider_slot_recovery` — `tenant_id`, `slot`, `slot_data` (legacy
  `provider_slot` JSON), `secret_id`, `secret_data` (legacy `provider_slot_secret` JSON, if present),
  `recovered_at`.
- `legacy_unbackfilled_llm_use_recovery` — `tenant_id`, `"use"`, `binding_data` (legacy
  `llm_use_binding` JSON), `provider_id`, `provider_data` (legacy `llm_provider` JSON, if present),
  `recovered_at`.

The same shape can mean an intentional post-cutover service delete or a genuine legacy row 0300 did
not backfill. These tables are not read by the application and have no grants to `agent_app`,
`agent_platform` or `agent_runtime`; RLS is enabled. They are listed in `agent_tenant_tables()` so
tenant erasure (`agent_tenant_purge`) removes them with the tenant.

## Inspect

Use a migration/owner Postgres connection (not the application role). Count first, then inspect one
tenant at a time; `secret_data` and `provider_data` contain sealed legacy credentials/metadata, so do
not paste them into tickets, chat or logs.

```sql
SELECT tenant_id, slot, secret_id, recovered_at
  FROM legacy_unbackfilled_provider_slot_recovery
 ORDER BY recovered_at;

SELECT tenant_id, "use", provider_id, recovered_at
  FROM legacy_unbackfilled_llm_use_recovery
 ORDER BY recovered_at;

SELECT tenant_id, slot, slot_data, secret_id, secret_data
  FROM legacy_unbackfilled_provider_slot_recovery
 WHERE tenant_id = '<tenant-uuid>';

SELECT tenant_id, "use", binding_data, provider_id, provider_data
  FROM legacy_unbackfilled_llm_use_recovery
 WHERE tenant_id = '<tenant-uuid>';
```

## Restore a real registration

1. Ask the tenant to confirm whether the service/binding was intentionally deleted. If it was a
   genuine pre-cutover registration, recreate it through the normal Services admin UI/API (canonical
   BYO service endpoint) and a current token from the provider.
2. Do not copy the legacy sealed bytes into `tenant_service_endpoint`: the legacy AAD scopes
   (`<tenant>:slot_key:<secret id>`, `<tenant>:llm_key:<provider id>`) differ from a newly sealed
   service token (`<tenant>:service_token:<endpoint id>`). Treat the legacy value as a credential
   reference only; if the plaintext token is unavailable, rotate it with the provider and save the
   new token.
3. Confirm the service resolves and the tenant's job accepts it, then clean up the recovery row.

## Clean up

After a row is restored or confirmed obsolete (or on a scheduled retention review), delete only the
reviewed rows in a transaction; record the tenant, slot/use and operator outside the database.

```sql
BEGIN;
DELETE FROM legacy_unbackfilled_provider_slot_recovery
 WHERE tenant_id = '<tenant-uuid>' AND slot = '<slot>';
DELETE FROM legacy_unbackfilled_llm_use_recovery
 WHERE tenant_id = '<tenant-uuid>' AND "use" = '<use>';
COMMIT;
```

For a tenant that is being erased, do not delete manually: `agent_tenant_purge` removes both tables'
rows for that tenant through `agent_tenant_tables()`.

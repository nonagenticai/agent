-- 0284 — the runtime role reads and writes the durable compile cache (0260).
--
-- The runtime processes (orchestrator, runner, interaction, probe) connect as `agent_runtime` and compile
-- `DesignOf::Draft` designs inside their own writable transactions; `release::compile`'s savepoint-guarded L2 cache
-- reads and writes `release_compile_cache`. 0260 granted the table only to `agent_app` and `agent_platform`, so every
-- runtime L2 load/store logged `release_compile_cache_read_failed` / `release_compile_cache_write_failed` with
-- `permission denied` (measured every 30 s on runtime pods). The table is a platform-wide AppCache: no tenant column,
-- no RLS, and a lost row only costs a compile. Forward-only, re-runnable.
GRANT SELECT, INSERT, UPDATE, DELETE ON release_compile_cache TO agent_runtime;

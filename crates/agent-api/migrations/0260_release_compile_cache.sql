-- 0260 — the compile cache has a durable second level (owner decision 2026-12-01: the cut fix is both async and
-- faster). `LayerCompiler::compile` caches an in-process LRU keyed by {selection, pins, revision}; a cold pod (or the
-- other replica) recompiled the same inputs from scratch, which is what made the cut slow. This table stores the same
-- compiled payload under the same key, so any process serves a warm compile.
--
-- Correctness relies on the key, unchanged from the in-process cache (crate::release::compile docs): `revision` counts
-- the platform store's layer / layer_row / layer_tag rows; rows are append-only revisions and tags are immutable, so
-- any change that can alter a compile inserts rows and changes the key. A stored payload is therefore never stale for
-- its key. Rows are evicted by least-recent use (the writer trims to a bounded window); the cache is a speed aid, so
-- losing a row only costs a compile.
--
-- Platform data: no tenant column, no RLS; `agent_app` reads and writes it from inside a tenant-scoped compile tx.
CREATE TABLE IF NOT EXISTS release_compile_cache (
    key          text PRIMARY KEY CHECK (btrim(key) <> ''),
    payload      jsonb NOT NULL,
    created_at   timestamptz NOT NULL DEFAULT now(),
    last_used_at timestamptz NOT NULL DEFAULT now()
);
CREATE INDEX IF NOT EXISTS release_compile_cache_used ON release_compile_cache (last_used_at DESC);
REVOKE ALL ON release_compile_cache FROM PUBLIC;
REVOKE ALL ON release_compile_cache FROM agent_app, agent_runtime, agent_platform;
-- Reads from every compiler caller, including the platform compile route's READ ONLY snapshot (agent_platform);
-- writes only from a tenant transaction (agent_app), always inside a savepoint.
GRANT SELECT, INSERT, UPDATE, DELETE ON release_compile_cache TO agent_app;
GRANT SELECT ON release_compile_cache TO agent_platform;

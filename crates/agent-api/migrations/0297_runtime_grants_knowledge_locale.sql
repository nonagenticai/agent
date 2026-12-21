-- 0297 — `agent_runtime` reads the document language for the multi-language knowledge locale filter
-- (`knowledge::kinds::filter_hits_for_locale`). 0128 granted only the supersedes columns, so the runtime's
-- `SELECT id, language FROM knowledge_upload` / `source` failed 42501 and the filter was skipped (logged
-- `knowledge_locale_filter_failed`). Column grants only: a source's config and an upload's object keys stay
-- unreadable. Forward-only, drift-tolerant.
GRANT SELECT (id, language) ON knowledge_upload TO agent_runtime;
GRANT SELECT (id, language) ON source TO agent_runtime;

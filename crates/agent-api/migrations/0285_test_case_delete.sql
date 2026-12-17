-- 0285 — a tenant may delete its own saved test cases (evaluation-assets cleanup).
--
-- 0061 granted `test_case` SELECT, INSERT, UPDATE only. `DELETE /api/jobs/{job}/test-cases/{id}` removes a saved
-- test case; RLS (tenant_isolation + job_scope) still scopes every delete to the caller's tenant and job.
GRANT DELETE ON test_case TO agent_app;

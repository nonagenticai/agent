-- 0293 — the explicit demo-tenant flag (`tenants.demo`). Forward-only (pre-prod).
--
-- A demo tenant is a showcase/sales tenant: its conversations are demonstrations and nobody staffs its handover
-- queue. An open production handover item past its due time on a demo tenant is not a customer waiting on staff,
-- so `AgentHandoverBreached` (`crate::bus_admin::count_breached`) skips demo tenants. A real tenant (`demo = false`,
-- the default) still counts every open prod item past its due time, whatever its `job_staff` team looks like —
-- an empty `job_staff` table means "every conversation worker", not "demo".
--
-- Only a platform super_admin sets the flag (`PATCH /api/tenants/{id}` {"demo": bool}, audited `tenant.demo`); the
-- column and `demo_set_by|at` are written only by `crate::tenants::lifecycle::set_demo`.
--
-- Backfill (2026-12-19): mark the demo/dev tenants that exist on prod, by id, each named here:
--   * 01a15961-d6af-73cc-a4c3-8dbce7e951b6 — "Demo Retail" (the proof/demo tenant; HO-113/118/125 past due)
--   * 01a26442-d758-764b-8847-367863e626d9 — "Demo MSP"
--   * 01a26e61-15a7-7428-9ee5-3103170ebf17 — "RaiseMyTickets Demo"
--   * abc57b6f-2ef5-4dbd-b96a-a4e4c88cc441 — "NonAgentic" (legacy dev/demo tenant; docs/runbooks/website-assistant.md)

ALTER TABLE tenants
    ADD COLUMN IF NOT EXISTS demo boolean NOT NULL DEFAULT false,
    ADD COLUMN IF NOT EXISTS demo_set_by text
        CHECK (demo_set_by IS NULL OR btrim(demo_set_by) <> ''),
    ADD COLUMN IF NOT EXISTS demo_set_at timestamptz;

UPDATE tenants
   SET demo = true, demo_set_by = 'migration:0293', demo_set_at = now(),
       updated_at = now(), updated_by = 'migration:0293'
 WHERE id IN ('01a15961-d6af-73cc-a4c3-8dbce7e951b6'::uuid,
              '01a26442-d758-764b-8847-367863e626d9'::uuid,
              '01a26e61-15a7-7428-9ee5-3103170ebf17'::uuid,
              'abc57b6f-2ef5-4dbd-b96a-a4e4c88cc441'::uuid)
   AND NOT demo;

#!/usr/bin/env bash
# Read-only 7-day gate audit (CALGUARD-3, issue #271). Prints one row per active job and gate asked in the
# last 7 days of live (`prod`) gate evaluations: tenant, job, gate, safety, verdicts, fired, fired_handover,
# fired_block, failed_open, failed_closed, under_threshold, fallback_model, the job-level evaluations and
# handover/block/failed/fallback totals, and the anomaly flags. Columns and flags: docs/runbooks/gate-audit-7d.md.
#
# Read-only by construction: the SQL (gate-audit-7d.sql) is one WITH ... SELECT with no ';'. Without a URL it
# goes through the owner's SELECT-only prod wrapper; with GATE_AUDIT_DATABASE_URL set (a fixture or a test DB)
# it runs inside BEGIN READ ONLY ... ROLLBACK.
#
#   scripts/audit/gate-audit-7d.sh
#   GATE_AUDIT_DATABASE_URL=postgres://... scripts/audit/gate-audit-7d.sh
set -euo pipefail
here=$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)
sql=$(cat "$here/gate-audit-7d.sql")
if [[ -n "${GATE_AUDIT_DATABASE_URL:-}" ]]; then
  psql "$GATE_AUDIT_DATABASE_URL" -X -q -v ON_ERROR_STOP=1 -P pager=off \
    -c 'BEGIN READ ONLY' -c "$sql" -c 'ROLLBACK'
else
  exec "${AGENT_PROD_SELECT:-$HOME/.claude/scripts/agent-prod-select.sh}" "$sql"
fi

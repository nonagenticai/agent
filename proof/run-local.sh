#!/usr/bin/env bash
# Run the agent proof end to end on this Mac against the REAL local platform stack.
#
#   BDD_URL=... LEAN_URL=... BDD_TENANT=... CLIENT_SECRET_FILE=... \
#     proof/run-local.sh --bin <frozen bin dir> [--fresh]
#
# BIN_DIR is a frozen bin directory (`agent-api agent-edge orchestrator runner
# interaction`), built by ~/.claude/scripts/cargo-guard.py build --workspace
# --locked (local Rust compilation is otherwise retired; see CLAUDE.md). The
# stack instance is the e2e one (PORT_BASE 200), never another session's.
#
# Services: bdd-playwright (6313) and lean4-prover (8812) have no public route.
# proof/forward.sh exposes them on strato-server's tailnet address for this Mac;
# export BDD_URL/LEAN_URL accordingly. Tokens are env only, never committed.
set -euo pipefail
ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
MAIN="$(cd "$(git -C "$ROOT" rev-parse --git-common-dir)/.." && pwd)"
export PORT_BASE="${PORT_BASE:-200}" PS_DB_SUFFIX="${PS_DB_SUFFIX:-_e2e}"
export PS_LOCAL_DIR="${PS_LOCAL_DIR:-$MAIN/target/local/platform-stack-e2e}"
export PS_WEB_DIR="${PS_WEB_DIR:-$ROOT/web}"
BIN="${BIN_DIR:-$ROOT/target/claude/debug}"
FRESH=0
while [ $# -gt 0 ]; do
  case "$1" in
    --bin) BIN="$2"; shift 2 ;;
    --fresh) FRESH=1; shift ;;
    *) echo "unknown argument: $1" >&2; exit 2 ;;
  esac
done
PS="$ROOT/scripts/local/platform-stack.sh"
WEB="http://127.0.0.1:$((3100 + PORT_BASE))"
say() { printf '[proof] %s\n' "$*"; }

[ -x "$BIN/agent-api" ] || { say "ERROR: no frozen agent-api in $BIN (pass --bin <dir>; build with cargo-guard.py)"; exit 2; }
[ -e "$PS_WEB_DIR/node_modules" ] || { say "ERROR: $PS_WEB_DIR/node_modules is missing (npm ci there)"; exit 2; }

if [ "$FRESH" = 1 ]; then
  # `up` has restart semantics: it also resets the edge's in-process session
  # bucket (10 new sessions per IP per hour, hard-coded), which a re-run needs.
  say "restarting the e2e platform-stack instance (PORT_BASE $PORT_BASE)"
  "$PS" up --bin "$BIN"
elif [ "$(curl -s -o /dev/null -w '%{http_code}' "$WEB/" || true)" = 000 ]; then
  say "booting the e2e platform-stack instance (PORT_BASE $PORT_BASE)"
  "$PS" up --bin "$BIN"
fi
if [ "$FRESH" = 1 ] || [ ! -f "$PS_LOCAL_DIR/journey.json" ]; then
  say "building the journey through the product routes (platform-stack smoke)"
  "$PS" smoke
fi

export PS_E2E_WEB="$WEB" PS_E2E_IDP="http://127.0.0.1:$((9452 + PORT_BASE))" PS_E2E_EDGE="http://localhost:$((8199 + PORT_BASE))"
export PS_E2E_JOURNEY="$PS_LOCAL_DIR/journey.json" PS_E2E_KCADMIN="http://127.0.0.1:$((9455 + PORT_BASE))" PS_E2E_LLM="http://127.0.0.1:$((9453 + PORT_BASE))/v1" PS_E2E_STRATA="http://127.0.0.1:$((9456 + PORT_BASE))" PS_E2E_INGEST="http://127.0.0.1:$((9454 + PORT_BASE))"
export PS_E2E_ARTIFACTS="http://127.0.0.1:$((9457 + PORT_BASE))"
# The console fixture writes one case_event row (see setup.mjs). Owner URL only,
# sourced from the ignored dependency env; never printed.
if [ -f "$MAIN/target/local/dependencies.env" ]; then
  set -a; . "$MAIN/target/local/dependencies.env"; set +a
  export PS_E2E_OWNER_URL="postgres://agent_dev_owner:${AGENT_DEV_POSTGRES_PASSWORD:?}@127.0.0.1:5433/agent_platform_stack${PS_DB_SUFFIX}"
fi
export AGENT_URL="$PS_E2E_WEB"

say "seeding the proof's knowledge passage"
node "$ROOT/proof/setup.mjs"

# The in-cluster services (proof/forward.sh exposes them on these local ports).
export LEAN_URL="${LEAN_URL:-http://127.0.0.1:8812}"
export KEYCLOAK_TOKEN_URL="${KEYCLOAK_TOKEN_URL:-http://127.0.0.1:18080/realms/secure-apps/protocol/openid-connect/token}"
export LICENSES_URL="${LICENSES_URL:-http://127.0.0.1:18544}"
export CLIENT_SECRET_FILE="${CLIENT_SECRET_FILE:-$ROOT/target/proof/client-secret}"

# No licence token on this box: generate inside the bdd pod (trusted lane).
if [ -z "${BDD_PACKAGE_ZIP:-}" ] && [ -z "${BDD_URL:-}" ]; then
  say "generating the BDD package through the in-cluster trusted lane"
  "$ROOT/proof/bdd-generate.sh"
  export BDD_PACKAGE_ZIP="$ROOT/target/proof/package.zip"
  export BDD_PACKAGE_META="$ROOT/target/proof/bdd-meta.json"
fi

say "running the proof (BDD suite + Lean) under the browser lease"
exec /usr/bin/python3 "$HOME/.claude/scripts/browser-lease.py" run --owner "agent-proof-$$" --wait 900 -- \
  node "$ROOT/proof/run.mjs"

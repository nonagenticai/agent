#!/usr/bin/env bash
# CI: the web e2e suite (web/tests/e2e) on the REAL local platform stack, on a Linux runner.
#
#   CI=true bash scripts/ci/web-e2e.sh
#
# The tenant's external system is scripts/local/ps-fake-demo.mjs (in memory), so `platform-stack.sh up
# --bin <dir>` needs no demo-backends binary any more: this runs entirely from `cargo build --bins`.
# It is DISPATCH-ONLY in ci-public.yml: a new red job must never sit on a PR's required path.
#
# 1. writes target/local/dependencies.env (0600) — the values platform-stack.sh sources;
# 2. starts the shared dependency containers under the names platform-stack.sh checks for
#    (agent-local-postgres-dev-1 :5433, agent-local-redis-dev-1 :6380), waits for healthy;
# 3. boots its OWN platform-stack instance (PORT_BASE 200: web 3300, api 8398, edge 8399, fake IdP
#    9652 …; databases *_e2e; Redis prefix ps_e2e:; state target/local/platform-stack-e2e);
# 4. runs the platform-stack smoke, which builds the whole journey through the product's own routes
#    and writes journey.json;
# 5. runs `npx playwright test --project=desktop` in web/ with PS_E2E_* exported (NOT scripts/local/web-e2e.sh: that
#    wraps Playwright in the macOS-only browser lease; CI is already serial).
# An EXIT trap always stops the stack and removes both containers.
set -euo pipefail
ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd)"
MAIN="$(cd "$(git -C "$ROOT" rev-parse --git-common-dir)/.." && pwd)"
PS="$ROOT/scripts/local/platform-stack.sh"

say() { printf '[ci-web-e2e] %s\n' "$*"; }
die() { printf '[ci-web-e2e] ERROR: %s\n' "$*" >&2; exit 1; }

[ "${CI:-}" = true ] || die "CI=true is required: this boots the full stack and a browser, never run it locally by accident"
for c in docker node npm psql openssl lsof; do command -v "$c" >/dev/null || die "$c not found"; done
[ "$(node -p 'process.versions.node.split(".")[0]')" -ge 24 ] || die "node >= 24 needed"

# ---- dependency passwords -------------------------------------------------------------------
# dependencies.env is SOURCED by platform-stack.sh (and by psql's \set ... `printf` escape), so a
# value outside this charset could execute as shell. Generate a hex secret when the caller did not
# supply one; refuse anything that is not shell-safe.
pick() {
  local name="$1" v="${!1:-}"
  [ -n "$v" ] || v="$(openssl rand -hex 24)"
  case "$v" in *[!A-Za-z0-9._~-]*) die "$name contains characters unsafe in a sourced env file (allowed: A-Za-z0-9._~-)";; esac
  printf '%s' "$v"
}
AGENT_DEV_POSTGRES_PASSWORD="$(pick AGENT_DEV_POSTGRES_PASSWORD)"
AGENT_DEV_REDIS_PASSWORD="$(pick AGENT_DEV_REDIS_PASSWORD)"
AGENT_DEMO_POSTGRES_PASSWORD="$(pick AGENT_DEMO_POSTGRES_PASSWORD)"
mkdir -p "$MAIN/target/local"
( umask 077; {
    echo "AGENT_DEV_POSTGRES_PASSWORD=$AGENT_DEV_POSTGRES_PASSWORD"
    echo "AGENT_DEV_REDIS_PASSWORD=$AGENT_DEV_REDIS_PASSWORD"
    echo "AGENT_DEMO_POSTGRES_PASSWORD=$AGENT_DEMO_POSTGRES_PASSWORD"
  } > "$MAIN/target/local/dependencies.env" )
chmod 600 "$MAIN/target/local/dependencies.env"
say "wrote $MAIN/target/local/dependencies.env (0600)"

# ---- the instance this run owns ---------------------------------------------------------------
export PORT_BASE=200 PS_DB_SUFFIX=_e2e
export PS_LOCAL_DIR="$MAIN/target/local/platform-stack-e2e"
PG_HOST_PORT=5433 REDIS_HOST_PORT=6380
PG_CONTAINER=agent-local-postgres-dev-1 REDIS_CONTAINER=agent-local-redis-dev-1

cleanup() {
  local rc=$?
  say "cleaning up (stack down, dependency containers removed)"
  "$PS" down >/dev/null 2>&1 || true
  docker rm -f "$PG_CONTAINER" "$REDIS_CONTAINER" >/dev/null 2>&1 || true
  exit "$rc"
}
trap cleanup EXIT

wait_healthy() {  # wait_healthy <container> <timeout-s>
  local name="$1" limit="$2" i=0 status
  until [ "$(docker inspect -f '{{.State.Health.Status}}' "$name" 2>/dev/null || true)" = healthy ]; do
    i=$((i + 2))
    if [ "$i" -ge "$limit" ]; then
      docker logs "$name" 2>&1 | tail -n 50 || true
      die "$name did not become healthy in ${limit}s"
    fi
    sleep 2
  done
  status="$(docker inspect -f '{{.State.Health.Status}}' "$name")"
  say "$name is $status"
}

# ---- dependency containers (the names and ports platform-stack.sh checks for) ------------------
say "starting postgres:19 on 127.0.0.1:$PG_HOST_PORT and redis:8.10.1-alpine on 127.0.0.1:$REDIS_HOST_PORT"
docker rm -f "$PG_CONTAINER" "$REDIS_CONTAINER" >/dev/null 2>&1 || true
docker run -d --name "$PG_CONTAINER" \
  --shm-size=1g \
  -e POSTGRES_USER=agent_dev_owner \
  -e POSTGRES_PASSWORD="$AGENT_DEV_POSTGRES_PASSWORD" \
  -e POSTGRES_DB=postgres \
  -p "127.0.0.1:$PG_HOST_PORT:$PG_HOST_PORT" \
  --health-cmd "pg_isready -p $PG_HOST_PORT -U agent_dev_owner -d postgres" \
  --health-interval 2s --health-timeout 5s --health-retries 30 \
  postgres:19 -p "$PG_HOST_PORT" -c max_connections=300 >/dev/null
docker run -d --name "$REDIS_CONTAINER" \
  -e REDISCLI_AUTH="$AGENT_DEV_REDIS_PASSWORD" \
  -p "127.0.0.1:$REDIS_HOST_PORT:$REDIS_HOST_PORT" \
  --health-cmd "redis-cli -p $REDIS_HOST_PORT ping" \
  --health-interval 2s --health-timeout 5s --health-retries 30 \
  redis:8.10.1-alpine redis-server --port "$REDIS_HOST_PORT" --requirepass "$AGENT_DEV_REDIS_PASSWORD" >/dev/null
wait_healthy "$PG_CONTAINER" 120
wait_healthy "$REDIS_CONTAINER" 120

# ---- the platform stack, the journey, then the browser suite -----------------------------------
say "booting the e2e platform-stack instance (PORT_BASE=$PORT_BASE, state $PS_LOCAL_DIR)"
"$PS" up --bin "$MAIN/target/debug"

say "building the journey through the product routes (platform-stack smoke)"
"$PS" smoke

say "exporting PS_E2E_* from PORT_BASE=$PORT_BASE"
export PS_E2E_WEB="http://127.0.0.1:$((3100 + PORT_BASE))"
export PS_E2E_IDP="http://127.0.0.1:$((9452 + PORT_BASE))"
export PS_E2E_EDGE="http://localhost:$((8199 + PORT_BASE))"
export PS_E2E_KCADMIN="http://127.0.0.1:$((9455 + PORT_BASE))"
export PS_E2E_LLM="http://127.0.0.1:$((9453 + PORT_BASE))/v1"
export PS_E2E_STRATA="http://127.0.0.1:$((9456 + PORT_BASE))"   # b8 fake strata: eval + query ranking
export PS_E2E_INGEST="http://127.0.0.1:$((9454 + PORT_BASE))"   # kc fake strata: __ingest hooks
export PS_E2E_ARTIFACTS="http://127.0.0.1:$((9457 + PORT_BASE))"
export PS_E2E_JOURNEY="$PS_LOCAL_DIR/journey.json"
# the stack database owner's URL (read-only checks by the acceptance spec); never echoed
export PS_E2E_OWNER_URL="postgres://agent_dev_owner:$AGENT_DEV_POSTGRES_PASSWORD@127.0.0.1:$PG_HOST_PORT/agent_platform_stack$PS_DB_SUFFIX"

# One project: the suite is serial (workers: 1, one stack, one journey) and the desktop project alone is ~half the
# run; the phone viewport is covered by the web unit suite's viewport tests. A CI run that covers both exceeds the
# job's budget on a shared runner.
say "running Playwright (desktop) in $ROOT/web"
cd "$ROOT/web"
npx playwright test --project=desktop

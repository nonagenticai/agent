#!/usr/bin/env bash
# Provision or verify the FIRST-PARTY service-account transport for one caller.
#
# A first-party service that composes with a job's system prompt authenticates as a
# Keycloak service account whose subject is a MEMBER of the job's tenant. That path
# skips the runtime release (and its gates), applies `instructions`, and needs no job
# API key. The full rationale is docs/runbooks/first-party-service-transport.md.
#
# What this script does, idempotently:
#   1. creates (or updates) one confidential Keycloak client in the agent realm with a
#      service account, no browser/direct grants, and an audience mapper for `agent`;
#   2. reads the service-account subject;
#   3. adds that subject as a member of the tenant (PUT /api/tenant/users/{sub});
#   4. prints an env block for the caller WITHOUT the client secret.
#
# --check only verifies steps 1-3 and proves one job chat call answers non-empty.
#
# Secrets are read from the environment or files, never printed:
#   KC_ADMIN_TOKEN            an admin access token (preferred), or
#   KC_ADMIN_USER / KC_ADMIN_PASSWORD (or KC_ADMIN_PASSWORD_FILE)
#   AGENT_TENANT_ADMIN_TOKEN  a member token holding tenant_admin for the tenant, or
#   AGENT_TENANT_ADMIN_CLIENT_ID / AGENT_TENANT_ADMIN_CLIENT_SECRET(_FILE)
#                             a service account that holds tenant_admin
#
# Usage:
#   scripts/agent-service-account.sh --client chat-bridge-agent --job site_authoring \
#     --tenant <tenant-uuid> [--check]
#
# Exit codes: 0 done/already present, 2 usage, 3 configuration missing, 4 refusal.
set -euo pipefail

KEYCLOAK_URL="${KEYCLOAK_URL:-https://auth.nonagentic.ai}"
KC_REALM="${KC_REALM:-agent}"
AGENT_API_URL="${AGENT_API_URL:-http://agent-api.agent.svc.cluster.local:8098}"
AGENT_AUDIENCE="${KEYCLOAK_AUDIENCE:-agent}"

CLIENT_ID=""
JOB=""
TENANT=""
CHECK_ONLY=0

usage() {
  sed -n '2,40p' "$0" | sed 's/^# \{0,1\}//'
}

die() {
  local code="$1"
  shift
  echo "error: $*" >&2
  exit "$code"
}

while [ "$#" -gt 0 ]; do
  case "$1" in
    --client) CLIENT_ID="${2:-}"; shift 2 ;;
    --job) JOB="${2:-}"; shift 2 ;;
    --tenant) TENANT="${2:-}"; shift 2 ;;
    --check) CHECK_ONLY=1; shift ;;
    --help|-h) usage; exit 0 ;;
    *) die 2 "unknown argument: $1" ;;
  esac
done

[ -n "$CLIENT_ID" ] || die 2 "--client is required"
[ -n "$JOB" ] || die 2 "--job is required"
[ -n "$TENANT" ] || die 2 "--tenant is required (the tenant uuid the job belongs to)"

command -v curl >/dev/null 2>&1 || die 3 "curl is required"
command -v jq >/dev/null 2>&1 || die 3 "jq is required"

# ── tokens ────────────────────────────────────────────────────────────────────
kc_admin_token() {
  if [ -n "${KC_ADMIN_TOKEN:-}" ]; then
    printf '%s' "$KC_ADMIN_TOKEN"
    return
  fi
  local password="${KC_ADMIN_PASSWORD:-}"
  if [ -z "$password" ] && [ -n "${KC_ADMIN_PASSWORD_FILE:-}" ]; then
    password="$(tr -d '\r\n' < "$KC_ADMIN_PASSWORD_FILE")"
  fi
  [ -n "${KC_ADMIN_USER:-}" ] && [ -n "$password" ] \
    || die 3 "set KC_ADMIN_TOKEN, or KC_ADMIN_USER with KC_ADMIN_PASSWORD(_FILE)"
  curl -fsS -X POST "$KEYCLOAK_URL/realms/master/protocol/openid-connect/token" \
    -H 'content-type: application/x-www-form-urlencoded' \
    --data-urlencode 'grant_type=password' \
    --data-urlencode 'client_id=admin-cli' \
    --data-urlencode "username=$KC_ADMIN_USER" \
    --data-urlencode "password=$password" \
    | jq -r '.access_token'
}

tenant_admin_token() {
  if [ -n "${AGENT_TENANT_ADMIN_TOKEN:-}" ]; then
    printf '%s' "$AGENT_TENANT_ADMIN_TOKEN"
    return
  fi
  local secret="${AGENT_TENANT_ADMIN_CLIENT_SECRET:-}"
  if [ -z "$secret" ] && [ -n "${AGENT_TENANT_ADMIN_CLIENT_SECRET_FILE:-}" ]; then
    secret="$(tr -d '\r\n' < "$AGENT_TENANT_ADMIN_CLIENT_SECRET_FILE")"
  fi
  [ -n "${AGENT_TENANT_ADMIN_CLIENT_ID:-}" ] && [ -n "$secret" ] \
    || die 3 "set AGENT_TENANT_ADMIN_TOKEN, or AGENT_TENANT_ADMIN_CLIENT_ID with its secret"
  curl -fsS -X POST "$KEYCLOAK_URL/realms/$KC_REALM/protocol/openid-connect/token" \
    -H 'content-type: application/x-www-form-urlencoded' \
    --data-urlencode 'grant_type=client_credentials' \
    --data-urlencode "client_id=$AGENT_TENANT_ADMIN_CLIENT_ID" \
    --data-urlencode "client_secret=$secret" \
    | jq -r '.access_token'
}

# ── Keycloak client ───────────────────────────────────────────────────────────
ADMIN_TOKEN="$(kc_admin_token)"
[ -n "$ADMIN_TOKEN" ] && [ "$ADMIN_TOKEN" != "null" ] || die 4 "Keycloak admin token refused"

admin() {
  local method="$1" path="$2"
  shift 2
  curl -fsS -X "$method" "$KEYCLOAK_URL/admin/realms/$KC_REALM$path" \
    -H "authorization: Bearer $ADMIN_TOKEN" \
    -H 'content-type: application/json' "$@"
}

CLIENT_UUID="$(admin GET "/clients?clientId=$CLIENT_ID" | jq -r '.[0].id // empty')"

if [ -z "$CLIENT_UUID" ] && [ "$CHECK_ONLY" -eq 0 ]; then
  admin POST /clients -d "$(jq -n --arg id "$CLIENT_ID" '{
    clientId: $id,
    name: $id,
    publicClient: false,
    serviceAccountsEnabled: true,
    standardFlowEnabled: false,
    directAccessGrantsEnabled: false,
    protocol: "openid-connect"
  }')" >/dev/null
  CLIENT_UUID="$(admin GET "/clients?clientId=$CLIENT_ID" | jq -r '.[0].id // empty')"
fi

if [ -z "$CLIENT_UUID" ]; then
  die 4 "client $CLIENT_ID does not exist; run without --check to create it"
fi

if [ "$CHECK_ONLY" -eq 0 ]; then
  # Force the flags even on an existing client: a browser flow on a machine
  # identity is how a first-party transport quietly becomes a user login.
  CUSTOM_ATTRS="$(printf '{"publicClient":false,"serviceAccountsEnabled":true,"standardFlowEnabled":false,"directAccessGrantsEnabled":false}')"
  admin PUT "/clients/$CLIENT_UUID" -d "$CUSTOM_ATTRS" >/dev/null
  # Audience mapper: the person path requires `aud` to contain the audience.
  if ! admin GET "/clients/$CLIENT_UUID/protocol-mappers/models" \
      | jq -e --arg aud "$AGENT_AUDIENCE" '.[] | select(.protocolMapper=="oidc-audience-mapper" and .config["included.custom.audience"]==$aud)' >/dev/null; then
    admin POST "/clients/$CLIENT_UUID/protocol-mappers/models" -d "$(jq -n --arg aud "$AGENT_AUDIENCE" '{
      name: "audience",
      protocol: "openid-connect",
      protocolMapper: "oidc-audience-mapper",
      config: {
        "included.custom.audience": $aud,
        "access.token.claim": "true",
        "id.token.claim": "false"
      }
    }')" >/dev/null
  fi
fi

SUBJECT="$(admin GET "/clients/$CLIENT_UUID/service-account-user" | jq -r '.id // empty')"
[ -n "$SUBJECT" ] || die 4 "client $CLIENT_ID has no service-account user"

# ── tenant membership ─────────────────────────────────────────────────────────
MEMBER_TOKEN="$(tenant_admin_token)"
[ -n "$MEMBER_TOKEN" ] && [ "$MEMBER_TOKEN" != "null" ] || die 4 "tenant admin token refused"

MEMBERSHIP="$(curl -sS -o /dev/null -w '%{http_code}' \
  -X PUT "$AGENT_API_URL/api/tenant/users/$SUBJECT" \
  -H "authorization: Bearer $MEMBER_TOKEN" \
  -H 'content-type: application/json' \
  -d "$(jq -n --arg tenant "$TENANT" '{tenant_id: $tenant, roles: []}')")"
case "$MEMBERSHIP" in
  200|201|204) : ;;
  403) die 4 "the tenant-admin token may not add members to tenant $TENANT" ;;
  *) die 4 "adding the member answered HTTP $MEMBERSHIP" ;;
esac

# ── output (never the secret) ─────────────────────────────────────────────────
echo "client:    $CLIENT_ID ($CLIENT_UUID)"
echo "subject:   $SUBJECT"
echo "tenant:    $TENANT"
echo "audience:  $AGENT_AUDIENCE"
echo
echo "Caller environment (the secret stays in its sealed secret):"
echo "  AGENT_PLATFORM_AUTH=service_account"
echo "  AGENT_PLATFORM_JOB=$JOB"
echo "  AGENT_PLATFORM_TOKEN_URL=$KEYCLOAK_URL/realms/$KC_REALM/protocol/openid-connect/token"
echo "  AGENT_PLATFORM_CLIENT_ID=$CLIENT_ID"
echo "  AGENT_PLATFORM_CLIENT_SECRET_FILE=/var/run/secrets/<name>/client-secret"
echo
echo "Agent deployment: KEYCLOAK_SERVICE_CLIENT_IDS must include $CLIENT_ID"

if [ "$CHECK_ONLY" -eq 1 ]; then
  # Prove one member-path call with the caller's own client-credentials token.
  SECRET="${AGENT_PLATFORM_CLIENT_SECRET:-}"
  if [ -z "$SECRET" ] && [ -n "${AGENT_PLATFORM_CLIENT_SECRET_FILE:-}" ]; then
    SECRET="$(tr -d '\r\n' < "$AGENT_PLATFORM_CLIENT_SECRET_FILE")"
  fi
  [ -n "$SECRET" ] || die 3 "--check needs AGENT_PLATFORM_CLIENT_SECRET(_FILE) for $CLIENT_ID"
  CALL_TOKEN="$(curl -fsS -X POST "$KEYCLOAK_URL/realms/$KC_REALM/protocol/openid-connect/token" \
    -H 'content-type: application/x-www-form-urlencoded' \
    --data-urlencode 'grant_type=client_credentials' \
    --data-urlencode "client_id=$CLIENT_ID" \
    --data-urlencode "client_secret=$SECRET" | jq -r '.access_token')"
  [ -n "$CALL_TOKEN" ] && [ "$CALL_TOKEN" != "null" ] || die 4 "the client's token request was refused"
  ANSWER="$(curl -fsS -X POST "$AGENT_API_URL/api/jobs/$JOB/chat/completions" \
    -H "authorization: Bearer $CALL_TOKEN" \
    -H 'content-type: application/json' \
    -d '{"messages":[{"role":"user","content":"Reply with the single word: ready"}],"max_tokens":8,"temperature":0}' \
    | jq -r '.choices[0].message.content // empty')"
  if [ -z "$ANSWER" ]; then
    die 4 "the member-path call answered an empty content"
  fi
  echo "check:     non-empty answer (${#ANSWER} characters) — PASS"
fi

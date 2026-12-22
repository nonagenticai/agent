#!/usr/bin/env bash
# Register the built-in image.generate operation on the agent platform through the documented
# SuperAdmin routes, and optionally tag the layers / cut+apply one tenant's release.
#
# Required (read from the environment, never printed):
#   AGENT_SUPER_ADMIN_BEARER  bearer of a super_admin account (Keycloak client role super_admin on
#                             client `agent` in the portal realm; docs/runbooks/super-admin-grant.md)
# Optional:
#   AGENT_API_URL             default https://agent.nonagentic.ai
#
# Usage:
#   scripts/platform-image-generate.sh --check [--tenant <tenant-uuid>:<job-key>]...
#   scripts/platform-image-generate.sh --apply
#   scripts/platform-image-generate.sh --tag
#   scripts/platform-image-generate.sh --release <tenant-uuid>:<job-key> [--release ...]
#       [--adopt-pin <job-layer-family>]   (default job/website_chat_agent)
#
# --check    report which platform rows, activity expectation, role grant and image object fields
#            exist; with --tenant (repeatable) also check the tenant's job expects image.generate
#            and has its prod route target {"kind":"builtin"}. Reads through the platform read routes
#            (the operation_expectation check reads the family export, which records one
#            platform.export audit row).
# --tenant   with --check: <tenant-uuid>:<job-key> whose operations and prod route are checked.
# --apply    idempotently create the image object, the image.generate operation, bind image to
#            orientation:site_faq (industry_dept/it_services/website_assistant), set the activity
#            expectation O, add the department operation_expectation row, and grant image.generate
#            to the website_chat_agent assistant. Does NOT tag, write a per-tenant job route or cut a
#            release (the per-job route is tenant-scoped and ensured by --release; see runbook §2.6).
# --tag      tag base, then industry_dept/it_services/website_assistant, then
#            job/website_chat_agent. Tagging publishes every untagged revision in the family, so
#            review pending drafts first (GET /api/platform/templates).
# --release  ensure the job's assistant role switch is on and its image.generate@prod route targets
#            {"kind":"builtin"} (PUT /api/jobs/{job}/operations/image.generate/routes/prod; when the
#            operation is not yet expected on the job's pins, run an apply:false adoption cut first),
#            then cut + apply with apply:true and adopt_pins=[--adopt-pin] unless pins were already
#            adopted. A failed cut nothing_to_adopt is retried once without adopt_pins; a failed cut
#            release_not_ready prints every blocking item and repairs a missing image.generate route
#            once. Prints the resulting template, current release and pins.
#
# Exit codes: 0 ok (--check: all present), 1 --check found missing items or an API/configuration
# failure, 2 usage, 3 missing configuration (bearer/curl/jq).
# See docs/runbooks/image-generate-platform-registration.md.
set -euo pipefail

API_URL="${AGENT_API_URL:-https://agent.nonagentic.ai}"
API_URL="${API_URL%/}"
ADOPT_PIN="job/website_chat_agent"
ACTION="check"
RELEASES=()
TENANTS=()

usage() {
  sed -n '2,/^set -euo pipefail$/p' "$0" | sed '$d' | sed 's/^# \{0,1\}//'
}

while [ "$#" -gt 0 ]; do
  case "$1" in
    --check) ACTION="check"; shift ;;
    --apply) ACTION="apply"; shift ;;
    --tag) ACTION="tag"; shift ;;
    --release)
      [ "$#" -ge 2 ] || { echo "error: --release needs <tenant-uuid>:<job-key>" >&2; exit 2; }
      RELEASES+=("$2"); ACTION="release"; shift 2 ;;
    --tenant)
      [ "$#" -ge 2 ] || { echo "error: --tenant needs <tenant-uuid>:<job-key>" >&2; exit 2; }
      TENANTS+=("$2"); shift 2 ;;
    --adopt-pin)
      [ "$#" -ge 2 ] || { echo "error: --adopt-pin needs a job-layer family" >&2; exit 2; }
      ADOPT_PIN="$2"; shift 2 ;;
    --help|-h) usage; exit 0 ;;
    *) echo "error: unknown argument: $1" >&2; usage >&2; exit 2 ;;
  esac
done

if [ "${#TENANTS[@]}" -gt 0 ] && [ "$ACTION" != "check" ]; then
  echo "error: --tenant is only valid with --check (use --release <tenant-uuid>:<job-key> for a release)" >&2
  exit 2
fi

if [ -z "${AGENT_SUPER_ADMIN_BEARER:-}" ]; then
  echo "error: set AGENT_SUPER_ADMIN_BEARER (a super_admin bearer; never commit or echo it)" >&2
  exit 3
fi
command -v curl >/dev/null 2>&1 || { echo "error: curl is required" >&2; exit 3; }
command -v jq >/dev/null 2>&1 || { echo "error: jq is required" >&2; exit 3; }

TMP="$(mktemp -d)"
trap 'rm -rf "$TMP"' EXIT
API_STATUS=""
API_BODY=""
ROUTE_KIND=""
ROUTE_ADOPTED=0
CUT_STATE=""
CUT_RELEASE_ID=""
CUT_APPLIED="false"
CUT_RESULT=""
CUT_ERROR_CODE=""
CUT_ERROR_JSON=""
PARSED_TENANT=""
PARSED_JOB=""

api() { # method path body [extra curl args...]
  local method="$1" path="$2" body="${3-}"
  shift 3 2>/dev/null || true
  local out="$TMP/body"
  if [ -n "$body" ]; then
    API_STATUS="$(curl -sS -o "$out" -w '%{http_code}' -X "$method" "$API_URL$path" \
      -H "Authorization: Bearer $AGENT_SUPER_ADMIN_BEARER" \
      -H 'Content-Type: application/json' "$@" --data-binary "$body")" \
      || { echo "error: curl failed: $method $path" >&2; exit 1; }
  else
    API_STATUS="$(curl -sS -o "$out" -w '%{http_code}' -X "$method" "$API_URL$path" \
      -H "Authorization: Bearer $AGENT_SUPER_ADMIN_BEARER" "$@")" \
      || { echo "error: curl failed: $method $path" >&2; exit 1; }
  fi
  API_BODY="$(cat "$out")"
}

err_code() { printf '%s' "$API_BODY" | jq -r '.error.code // empty' 2>/dev/null || true; }

fail() {
  echo "error: $1" >&2
  if [ -n "$API_BODY" ]; then
    printf '%s\n' "$API_BODY" | jq -c '.error // .' 2>/dev/null >&2 || printf '%s\n' "$API_BODY" >&2
  fi
  exit 1
}

expect_status() { # expected... (space separated)
  local want
  for want in $1; do
    [ "$API_STATUS" = "$want" ] && return 0
  done
  fail "$2 (HTTP $API_STATUS)"
}

IMAGE_FIELDS_REQUIRED='["prompt","seed","attachment","document","message_id","width","height","elapsed_ms"]'

image_fields_present() {
  printf '%s' "$API_BODY" | jq -e --argjson want "$IMAGE_FIELDS_REQUIRED" \
    '.fields | map(.field) | contains($want)' >/dev/null
}

image_op_metadata_ok() {
  printf '%s' "$API_BODY" | jq -e \
    '.items[] | select(.key == "image.generate") | select(.side_effect == "W" and .modality == "do" and .identity_level == "0" and (.input_fields | contains(["prompt", "seed"])))' >/dev/null
}

parse_tenant_spec() { # spec what
  local spec="$1" what="${2:-target}"
  PARSED_TENANT="${spec%%:*}"
  PARSED_JOB="${spec#*:}"
  [ "$PARSED_TENANT" != "$spec" ] && [ -n "$PARSED_TENANT" ] && [ -n "$PARSED_JOB" ] || {
    echo "error: $what wants <tenant-uuid>:<job-key>, got $spec" >&2
    exit 2
  }
  case "$PARSED_TENANT" in
    [0-9a-fA-F]*-[0-9a-fA-F]*-[0-9a-fA-F]*-[0-9a-fA-F]*-[0-9a-fA-F]*) ;;
    *) echo "error: tenant is not a uuid: $PARSED_TENANT" >&2; exit 2 ;;
  esac
}

check_tenant_routes() {
  local ok=0 spec tenant job tenant_header kind
  for spec in "${TENANTS[@]}"; do
    parse_tenant_spec "$spec" "--check"
    tenant="$PARSED_TENANT"
    job="$PARSED_JOB"
    tenant_header="X-Active-Tenant-Id: $tenant"
    api GET "/api/jobs/$job/operations" "" -H "$tenant_header"
    if [ "$API_STATUS" != "200" ]; then
      echo "failed: GET /api/jobs/$job/operations in $tenant (HTTP $API_STATUS)"; ok=1
      continue
    fi
    if printf '%s' "$API_BODY" | jq -e '.ops[]? | select(.object == "image" and .verb == "generate")' >/dev/null; then
      echo "ok: job $job ($tenant) expects image.generate"
    else
      echo "missing: job $job ($tenant) does not expect image.generate on its pinned tags"; ok=1
    fi
    kind="$(printf '%s' "$API_BODY" \
      | jq -r '[.routes[]? | select(.object == "image" and .verb == "generate" and .env == "prod") | .target.kind][0] // empty')"
    if [ "$kind" = "builtin" ]; then
      echo "ok: job $job ($tenant) route image.generate@prod -> builtin"
    elif [ -n "$kind" ]; then
      echo "wrong: job $job ($tenant) route image.generate@prod targets $kind (want builtin)"; ok=1
    else
      echo "missing: job $job ($tenant) route image.generate@prod -> builtin"; ok=1
    fi
  done
  return "$ok"
}

image_route_kind() { # tenant_header job (sets ROUTE_KIND)
  local tenant_header="$1" job="$2"
  api GET "/api/jobs/$job/operations" "" -H "$tenant_header"
  expect_status "200" "GET operations for $job"
  ROUTE_KIND="$(printf '%s' "$API_BODY" \
    | jq -r '[.routes[]? | select(.object == "image" and .verb == "generate" and .env == "prod") | .target.kind][0] // empty')"
}

wait_cut() { # tenant_header job cut_id (sets CUT_* globals)
  local tenant_header="$1" job="$2" cut_id="$3" tries=0 state
  CUT_STATE=""
  CUT_RELEASE_ID=""
  CUT_APPLIED="false"
  CUT_RESULT=""
  CUT_ERROR_CODE=""
  CUT_ERROR_JSON=""
  while [ "$tries" -lt 60 ]; do
    api GET "/api/jobs/$job/releases/cuts/$cut_id" "" -H "$tenant_header"
    expect_status "200" "poll cut $cut_id"
    state="$(printf '%s' "$API_BODY" | jq -r '.state')"
    case "$state" in
      succeeded)
        CUT_STATE="succeeded"
        CUT_RELEASE_ID="$(printf '%s' "$API_BODY" \
          | jq -r '.release_id // .result.release.id // .result.release.release_id // empty')"
        CUT_APPLIED="$(printf '%s' "$API_BODY" | jq -r '.result.applied // false')"
        CUT_RESULT="$(printf '%s' "$API_BODY" | jq -c '.result')"
        return 0 ;;
      failed)
        CUT_STATE="failed"
        CUT_ERROR_CODE="$(printf '%s' "$API_BODY" | jq -r '.error.code // empty')"
        CUT_ERROR_JSON="$(printf '%s' "$API_BODY" | jq -c '.error')"
        return 0 ;;
      queued|running)
        tries=$((tries + 1))
        sleep 2 ;;
      *)
        fail "cut $cut_id has unexpected state $state" ;;
    esac
  done
  fail "cut $cut_id did not finish within 120 seconds"
}

queue_adoption_cut() { # tenant_header job seen
  local tenant_header="$1" job="$2" seen="$3" body cut_id
  body="$(jq -nc --argjson seen "$seen" --arg pin "$ADOPT_PIN" \
    '{apply: false, selection_seen_at: $seen, adopt_pins: [$pin]}')"
  api POST "/api/jobs/$job/releases" "$body" -H "$tenant_header"
  if [ "$API_STATUS" = "409" ]; then
    case "$(err_code)" in
      cut_in_progress) fail "a cut is already running for $job; wait for it and retry" ;;
      nothing_to_adopt)
        echo "  adoption cut: job already pins the newest $ADOPT_PIN (nothing_to_adopt)"
        ROUTE_ADOPTED=1
        return 0 ;;
      *) fail "queue adoption cut for $job (HTTP $API_STATUS)" ;;
    esac
  fi
  expect_status "202" "queue adoption cut for $job"
  cut_id="$(printf '%s' "$API_BODY" | jq -r '.cut.id')"
  [ -n "$cut_id" ] && [ "$cut_id" != "null" ] || fail "cut response has no id"
  wait_cut "$tenant_header" "$job" "$cut_id"
  if [ "$CUT_STATE" = "succeeded" ]; then
    echo "  adoption cut succeeded: release $CUT_RELEASE_ID (apply:false; pins adopted, not applied)"
    ROUTE_ADOPTED=1
    return 0
  fi
  if [ "$CUT_ERROR_CODE" = "nothing_to_adopt" ]; then
    echo "  adoption cut $cut_id: nothing_to_adopt (job already pins the newest $ADOPT_PIN)"
    ROUTE_ADOPTED=1
    return 0
  fi
  fail "adoption cut $cut_id failed for $job: $CUT_ERROR_JSON"
}

ensure_image_route() { # tenant_header job seen
  local tenant_header="$1" job="$2" seen="$3" kind
  image_route_kind "$tenant_header" "$job"
  kind="$ROUTE_KIND"
  if [ "$kind" = "builtin" ]; then
    echo "  route image.generate@prod: builtin (already present)"
    return 0
  fi
  echo "  route image.generate@prod: ${kind:-missing}; setting target to builtin"
  api PUT "/api/jobs/$job/operations/image.generate/routes/prod" \
    '{"target":{"kind":"builtin"}}' -H "$tenant_header"
  if [ "$API_STATUS" = "404" ] && [ "$(err_code)" = "operation_not_expected" ]; then
    echo "  image.generate is not expected on the job's current pins; adopting $ADOPT_PIN with apply:false first"
    queue_adoption_cut "$tenant_header" "$job" "$seen"
    api PUT "/api/jobs/$job/operations/image.generate/routes/prod" \
      '{"target":{"kind":"builtin"}}' -H "$tenant_header"
    if [ "$API_STATUS" = "404" ] && [ "$(err_code)" = "operation_not_expected" ]; then
      fail "image.generate is still not expected by job $job after adopting $ADOPT_PIN; check --apply/--tag and the job's pins"
    fi
  fi
  expect_status "200" "set builtin route image.generate/prod for $job"
  if ! printf '%s' "$API_BODY" \
    | jq -e '.route.object == "image" and .route.verb == "generate" and .route.env == "prod" and .route.target.kind == "builtin"' >/dev/null; then
    fail "PUT route response did not confirm image.generate@prod -> builtin"
  fi
  echo "  route image.generate@prod: builtin (set)"
}

IMAGE_OBJECT=$(cat <<'JSON'
{
  "object": "image",
  "layer_key": "base",
  "label": "Image",
  "tier": "base",
  "description": "A rendered image produced by image.generate.",
  "fields": [
    {"field": "prompt", "data_type": "text", "required": true, "description": "What to draw (1 to 4000 characters)."},
    {"field": "seed", "data_type": "int", "description": "A non-negative seed for a reproducible image (optional)."},
    {"field": "attachment", "data_type": "json", "description": "The conversation attachment reference."},
    {"field": "document", "data_type": "string", "description": "The conveyor document id of the rendered PNG."},
    {"field": "message_id", "data_type": "string", "description": "The agent message the attachment is linked to."},
    {"field": "width", "data_type": "int", "description": "Rendered width in pixels."},
    {"field": "height", "data_type": "int", "description": "Rendered height in pixels."},
    {"field": "elapsed_ms", "data_type": "int", "description": "Render time in milliseconds."}
  ]
}
JSON
)

IMAGE_OPERATION=$(cat <<'JSON'
{
  "object": "image",
  "verb": "generate",
  "layer_key": "base",
  "modality": "do",
  "op_kind": "standard",
  "is_derive": false,
  "guard_rules": [],
  "identity_level": "0",
  "side_effect": "W",
  "confirm_back": true,
  "idempotency": "key",
  "input_fields": ["prompt", "seed"],
  "output_fields": ["attachment", "document", "message_id", "width", "height", "seed", "elapsed_ms"],
  "description": "Text-to-image render through the conveyor Jeveration action, stored as a conversation attachment and posted as an agent message.",
  "extra_errors": [
    "invalid_input", "image_throttled", "image_rate_limited", "image_unavailable",
    "image_refused", "image_unconfigured", "conveyor_unconfigured"
  ]
}
JSON
)

check_state() {
  local ok=0
  api GET "/api/platform/objects/image" ""
  if [ "$API_STATUS" = 200 ]; then
    if image_fields_present; then
      echo "ok: object image exists with required fields"
    else
      echo "incomplete: object image exists but lacks required fields"; ok=1
    fi
  elif [ "$API_STATUS" = 404 ]; then
    echo "missing: object image"; ok=1
  else fail "GET /api/platform/objects/image"; fi

  api GET "/api/platform/operations?object=image" ""
  expect_status "200" "GET /api/platform/operations?object=image"
  if printf '%s' "$API_BODY" | jq -e '.items[] | select(.key == "image.generate")' >/dev/null; then
    if image_op_metadata_ok; then
      echo "ok: operation image.generate exists with expected metadata"
    else
      echo "incomplete: operation image.generate metadata differs (want side_effect W, modality do, identity_level 0, inputs prompt/seed)"; ok=1
    fi
  else
    echo "missing: operation image.generate"; ok=1
  fi

  api GET "/api/platform/agent-roles?job=website_chat_agent" ""
  expect_status "200" "GET /api/platform/agent-roles?job=website_chat_agent"
  if printf '%s' "$API_BODY" \
    | jq -e '.items[] | select(.role == "assistant") | .grants[] | select(.object == "image" and .verb == "generate")' >/dev/null; then
    echo "ok: assistant role grants image.generate"
  else
    echo "missing: assistant role grant image.generate"; ok=1
  fi

  api GET "/api/platform/journeys/it_services?department=website_assistant" ""
  expect_status "200" "GET /api/platform/journeys/it_services?department=website_assistant"
  if printf '%s' "$API_BODY" \
    | jq -e '.activities[] | select(.key == "orientation:site_faq") | .operations[] | select(.op == "image.generate")' >/dev/null; then
    echo "ok: activity orientation:site_faq expects image.generate"
  else
    echo "missing: activity orientation:site_faq operation expectation"; ok=1
  fi
  if printf '%s' "$API_BODY" \
    | jq -e '.activities[] | select(.key == "orientation:site_faq") | .objects[] | select(.object == "image")' >/dev/null; then
    echo "ok: activity orientation:site_faq binds object image"
  else
    echo "missing: activity orientation:site_faq object binding"; ok=1
  fi

  api GET "/api/layers" ""
  expect_status "200" "GET /api/layers"
  if printf '%s' "$API_BODY" | jq -e '.items[] | select(.key == "industry_dept/it_services/website_assistant")' >/dev/null; then
    api GET "/api/platform/export?family=industry_dept.it_services.website_assistant" ""
    expect_status "200" "GET department family export"
    if printf '%s' "$API_BODY" \
      | jq -e '.rows[] | select(.kind == "operation_expectation" and .key == "image.generate" and .is_current == true and .op != "tombstone")' >/dev/null; then
      echo "ok: department operation_expectation image.generate exists"
    else
      echo "missing: department operation_expectation image.generate"; ok=1
    fi
  else
    echo "missing: department layer industry_dept/it_services/website_assistant"; ok=1
  fi

  if [ "${#TENANTS[@]}" -gt 0 ]; then
    check_tenant_routes || ok=1
  else
    echo "note: per-job route check skipped (pass --tenant <tenant-uuid>:<job-key>)"
  fi
  return "$ok"
}

apply_platform() {
  # 2.1 object
  api GET "/api/platform/objects/image" ""
  if [ "$API_STATUS" = 404 ] && [ "$(err_code)" = "object_not_found" ]; then
    api POST "/api/platform/objects" "$IMAGE_OBJECT"
    expect_status "201" "create object image"
    echo "created: object image"
  else
    expect_status "200" "GET /api/platform/objects/image"
    image_fields_present \
      || fail "existing object image lacks required fields; add them with PUT /api/platform/objects/image/fields/{field} first (see GET /api/platform/objects/image)"
    echo "present: object image with required fields"
  fi

  # 2.2 operation
  api GET "/api/platform/operations?object=image" ""
  expect_status "200" "GET /api/platform/operations?object=image"
  if printf '%s' "$API_BODY" | jq -e '.items[] | select(.key == "image.generate")' >/dev/null; then
    image_op_metadata_ok \
      || fail "existing operation image.generate metadata differs from expected (side_effect W, modality do, identity_level 0, inputs prompt/seed); inspect GET /api/platform/operations?object=image"
    echo "present: operation image.generate with expected metadata"
  else
    api POST "/api/platform/operations" "$IMAGE_OPERATION"
    expect_status "201" "create operation image.generate"
    echo "created: operation image.generate"
  fi

  # 2.3 object binding
  api GET "/api/platform/journeys/it_services?department=website_assistant" ""
  expect_status "200" "GET /api/platform/journeys/it_services?department=website_assistant"
  if printf '%s' "$API_BODY" \
    | jq -e '.activities[] | select(.key == "orientation:site_faq") | .objects[] | select(.object == "image")' >/dev/null; then
    echo "present: activity object binding image"
  else
    api PUT \
      "/api/platform/journeys/it_services/activities/orientation:site_faq/objects/image?department=website_assistant" \
      '{"role": "context", "fields": ["prompt", "seed"], "required_inputs": ["prompt"]}'
    expect_status "200" "bind image object to orientation:site_faq"
    echo "updated: activity object binding image"
  fi

  # 2.4 activity operation expectation
  if printf '%s' "$API_BODY" \
    | jq -e '.activities[] | select(.key == "orientation:site_faq") | .operations[] | select(.op == "image.generate")' >/dev/null; then
    echo "present: activity expectation image.generate"
  else
    api PUT \
      "/api/platform/journeys/it_services/activities/orientation:site_faq/operations/image.generate?department=website_assistant" \
      '{"expectation": "O"}'
    expect_status "200" "set activity expectation image.generate"
    echo "updated: activity expectation image.generate (O)"
  fi

  # 2.4b department operation_expectation summary row
  api GET "/api/layers" ""
  expect_status "200" "GET /api/layers"
  local dept_id
  dept_id="$(printf '%s' "$API_BODY" \
    | jq -r '.items[] | select(.key == "industry_dept/it_services/website_assistant") | .id' | head -1)"
  [ -n "$dept_id" ] || fail "layer industry_dept/it_services/website_assistant not found"
  api POST "/api/layers/$dept_id/rows" \
    '{"kind": "operation_expectation", "key": "image.generate", "op": "add", "fields": {"label": "image.generate", "summary": "optional"}}'
  if [ "$API_STATUS" = 201 ]; then
    echo "created: department operation_expectation image.generate"
  elif [ "$API_STATUS" = 409 ] && [ "$(err_code)" = "duplicate_add" ]; then
    echo "present: department operation_expectation image.generate"
  else
    fail "add operation_expectation row (HTTP $API_STATUS)"
  fi

  # 2.5 assistant role grant
  api GET "/api/platform/agent-roles?job=website_chat_agent" ""
  expect_status "200" "GET /api/platform/agent-roles?job=website_chat_agent"
  if printf '%s' "$API_BODY" \
    | jq -e '.items[] | select(.role == "assistant") | .grants[] | select(.object == "image" and .verb == "generate")' >/dev/null; then
    echo "present: assistant grant image.generate"
  else
    api POST "/api/platform/agent-roles/website_chat_agent/assistant/grants" \
      '{"op": "image.generate", "modalities": ["do"]}'
    expect_status "200 201" "add assistant grant image.generate"
    echo "created: assistant grant image.generate"
  fi
}

tag_family() { # slug note
  api POST "/api/platform/templates/$1/tags" "$(jq -nc --arg n "$2" '{note: $n}')"
  if [ "$API_STATUS" = 201 ]; then
    echo "tagged: $(printf '%s' "$API_BODY" | jq -r '.layer_key + "@v" + (.version | tostring)')"
  elif [ "$API_STATUS" = 409 ] && [ "$(err_code)" = "nothing_to_tag" ]; then
    echo "already tagged: $1 (nothing_to_tag)"
  else
    fail "tag $1 (HTTP $API_STATUS)"
  fi
}

tag_layers() {
  tag_family "base" "image.generate platform registration: image object + operation"
  tag_family "industry_dept.it_services.website_assistant" "image.generate platform registration: activity expectation"
  tag_family "job.website_chat_agent" "image.generate platform registration: assistant grant"
}

release_one() { # tenant:job
  local spec="$1" tenant job
  parse_tenant_spec "$spec" "--release"
  tenant="$PARSED_TENANT"
  job="$PARSED_JOB"
  local tenant_header="X-Active-Tenant-Id: $tenant"
  ROUTE_ADOPTED=0
  echo "release: tenant $tenant job $job (adopt_pins=[$ADOPT_PIN])"

  # the per-job assistant switch must be on as well as the platform role (job_agent_role_setting.enabled)
  api GET "/api/jobs/$job/toolsets" "" -H "$tenant_header"
  expect_status "200" "GET toolsets for $job in $tenant"
  local job_enabled
  job_enabled="$(printf '%s' "$API_BODY" | jq -r '.roles[] | select(.role == "assistant") | .enabled_job // empty')"
  if [ "$job_enabled" != "true" ]; then
    api PUT "/api/jobs/$job/toolsets/assistant/enabled" '{"enabled": true}' -H "$tenant_header"
    expect_status "200" "enable assistant role for $job in $tenant"
    echo "  enabled assistant role switch for $job"
  else
    echo "  assistant role switch already enabled for $job"
  fi

  api GET "/api/jobs/$job/target" "" -H "$tenant_header"
  expect_status "200" "GET target for $job in $tenant"
  local seen body cut_id result release_id used_adopt=1 route_repaired=0
  seen="$(printf '%s' "$API_BODY" | jq -c '.selection_updated_at // null')"

  # Release readiness requires a stored prod route for every activity operation (R and O), so ensure
  # image.generate@prod -> builtin before cutting. The PUT answers 404 operation_not_expected until
  # the job's pins adopt the new tags: then run an apply:false adoption cut first (it moves jobs.pins
  # without the publish gate), and the final cut runs without adopt_pins.
  ensure_image_route "$tenant_header" "$job" "$seen"
  if [ "$ROUTE_ADOPTED" = "1" ]; then
    used_adopt=0
  fi

  while :; do
    body="$(jq -nc --argjson seen "$seen" --arg pin "$ADOPT_PIN" --argjson adopt "$used_adopt" \
      'if $adopt == 1 then {apply: true, selection_seen_at: $seen, adopt_pins: [$pin]} else {apply: true, selection_seen_at: $seen} end')"
    api POST "/api/jobs/$job/releases" "$body" -H "$tenant_header"
    if [ "$API_STATUS" = "409" ]; then
      case "$(err_code)" in
        nothing_to_publish)
          echo "  already current (nothing_to_publish); verify pins with GET /api/jobs/$job"
          return 0 ;;
        cut_in_progress)
          fail "a cut is already running for $job; wait for it and retry" ;;
        *)
          fail "queue release cut for $job in $tenant (HTTP $API_STATUS)" ;;
      esac
    fi
    expect_status "202" "queue release cut for $job in $tenant"
    cut_id="$(printf '%s' "$API_BODY" | jq -r '.cut.id')"
    [ -n "$cut_id" ] && [ "$cut_id" != "null" ] || fail "cut response has no id"
    wait_cut "$tenant_header" "$job" "$cut_id"

    if [ "$CUT_STATE" = "succeeded" ]; then
      release_id="$CUT_RELEASE_ID"
      result="$CUT_RESULT"
      echo "  cut succeeded: $result"
      if [ -n "$release_id" ] && [ "$CUT_APPLIED" != "true" ]; then
        api POST "/api/jobs/$job/releases/$release_id/apply" "" -H "$tenant_header"
        expect_status "200" "apply release $release_id"
        echo "  applied release $release_id"
      fi
      api GET "/api/jobs/$job" "" -H "$tenant_header"
      expect_status "200" "GET job $job after release"
      echo "  job: template=$(printf '%s' "$API_BODY" | jq -r '.template') current_release=$(printf '%s' "$API_BODY" | jq -r '.current_release.id') pins=$(printf '%s' "$API_BODY" | jq -c '.pins')"
      return 0
    fi

    # failed cut. adopted_pins runs in the cut worker, so nothing_to_adopt surfaces here, not as a POST 409.
    if [ "$used_adopt" = "1" ] && [ "$CUT_ERROR_CODE" = "nothing_to_adopt" ]; then
      echo "  cut $cut_id failed nothing_to_adopt (job already pins the newest $ADOPT_PIN); retrying without adopt_pins"
      used_adopt=0
      continue
    fi
    if [ "$CUT_ERROR_CODE" = "release_not_ready" ]; then
      echo "  cut $cut_id failed release_not_ready: $(printf '%s' "$CUT_ERROR_JSON" | jq -r '.message // empty')"
      printf '%s' "$CUT_ERROR_JSON" \
        | jq -r '.blocking[]? | "    blocking: [\(.code)] \(.subject): \(.message)"' || true
      if [ "$route_repaired" = "0" ] && printf '%s' "$CUT_ERROR_JSON" \
        | jq -e '[.blocking[]? | select((.subject // "") | startswith("image.generate@prod"))] | length > 0' >/dev/null; then
        route_repaired=1
        echo "  repairing the image.generate prod route and retrying the release once"
        ensure_image_route "$tenant_header" "$job" "$seen"
        if [ "$ROUTE_ADOPTED" = "1" ]; then
          used_adopt=0
        fi
        continue
      fi
      fail "cut $cut_id failed release_not_ready for $job: fix the blocking items above (do not bypass the publish gate)"
    fi
    fail "cut $cut_id failed for $job: $CUT_ERROR_JSON"
  done
}

case "$ACTION" in
  check) check_state || exit 1 ;;
  apply) apply_platform ;;
  tag) tag_layers ;;
  release)
    [ "${#RELEASES[@]}" -gt 0 ] || { echo "error: --release needs <tenant-uuid>:<job-key>" >&2; exit 2; }
    for spec in "${RELEASES[@]}"; do release_one "$spec"; done ;;
esac

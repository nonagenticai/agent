# Runbook — registering `image.generate` on the agent platform

`image.generate` is a runtime built-in (`crates/agent-api/src/runtime/catalog.rs` `builtin_defs` and
`runtime/runner/image.rs`): the agent renders a text-to-image through Conveyor's Jeveration action and stores the
PNG as a conversation attachment. The runtime knows the operation even when the platform catalogue has no row for it,
but the platform authoring routes do not:

- The role editor's operation catalogue (`crates/agent-api/src/platform/routes/gates/roles.rs` `catalogue`) reads
  `layer_head` rows of kind `operation` only. Adding a grant for an operation without a platform row answers 422
  `unknown_operation`.
- The journey designer (`journey/designer.rs` `set_operation` / `bind_object`) resolves operations and their objects
  from the head model, so an activity cannot bind or expect an object/operation that is not in the catalogue.
- The toolset gate (`job_design/toolset.rs` `Toolsets::rows`) marks a grant the activity does not expect as N2; the
  activity must list `image.generate` as an operation expectation (R or O) for the assistant to run it.
- Release readiness (`release/derive.rs` `operations()` + `connectors/readiness.rs` `unrouted_prod`) requires a
  tested Production route for **every** operation an activity lists, whether its expectation is `R` or `O`, and
  reads stored `operation_route` rows (the runtime's built-in default does not satisfy it). Each target job needs
  `image.generate@prod` routed to `{"kind": "builtin"}` before a release can apply; see §2.6.
- A job runs the release cut from its pinned tags. Template edits reach a job only through new tags and a
  cut + apply.

The boot seeder is gone (migration 0220; platform rows are authored through the platform routes only), so this
registration is a **super_admin platform edit**, not a migration or repo seed. Do not insert `layer_row` rows by SQL:
the routes write the revisions, audit rows, hashes and tags the model relies on.

## Scope measured live 2026-12-21

- `base` layer: no `image` object and no `image.generate` operation row. The built-in operation rows that do exist
  (`knowledge.search`, `credential.verify`, `rule.evaluate`; and `surface.show` as a `standard` row) are the pattern
  to follow: `op_kind: "standard"`, `builtin: false`.
- `industry_dept/it_services/website_assistant`: activity `orientation:site_faq` lists `knowledge.search`,
  `surface.show` and the five MCP `tool.*` operations; no `image.generate`.
- `job/website_chat_agent`: assistant role enabled, `max_side_effect: "W"`, 8 grants, none `image.generate`.
- Latest tags: `base@v31`, `industry_dept/it_services/website_assistant@v21`, `job/website_chat_agent@v16`.
- Jobs pinning `job/website_chat_agent@v16` and `industry_dept/it_services/website_assistant@v21`:

  | tenant | tenant UUID | job(s) |
  |---|---|---|
  | nonagentic.ai | `01a27d3f-14d0-7071-9340-623d880bb12a` | `website_chat` |
  | NonAgentic (legacy, archived) | `abc57b6f-2ef5-4dbd-b96a-a4e4c88cc441` | archived: `website_chat`, `website_chat_validator` |

  `raisemytickets.com` and `merqi.nl` run `website_chat` on `job/rmt_web_agent` + `industry_dept/it_services/rmt_web`
  and `job/merqi_web_agent` + `industry_dept/it_services/merqi_web`; they are separate templates and are not changed
  by this runbook. If they should also expose `image.generate`, repeat the journey and grant steps on those
  departments/job layers, tag them, and cut/apply those tenants too.

## Required role and authentication

Every route below is `SuperAdmin` (403 `super_admin_required` otherwise): the Keycloak client role `super_admin` on
client `agent` in the `portal` realm (see [super-admin-grant.md](super-admin-grant.md)). There is no headless
super_admin credential in the repository or local configs; use the bearer of a signed-in super_admin person.

Never paste the bearer into a file, shell history, issue or PR. Put it in an environment variable for one command:

```bash
export AGENT_SUPER_ADMIN_BEARER='<bearer>'
export AGENT_API_URL='https://agent.nonagentic.ai'   # default
```

The platform routes take no `X-Active-Tenant-Id`; the release routes run as the super_admin in a tenant and take
`X-Active-Tenant-Id: <tenant-uuid>`.

## 1. Check the current state

```bash
scripts/platform-image-generate.sh --check
scripts/platform-image-generate.sh --check \
  --tenant 01a27d3f-14d0-7071-9340-623d880bb12a:website_chat
```

`--check` exits 1 while anything is missing (normal before the registration, and for the route until §2.6/§4 adds
it). With `--tenant <tenant-uuid>:<job-key>` (repeatable) it also reads `GET /api/jobs/{job}/operations` in that
tenant and reports whether the job expects `image.generate` and has its `image.generate@prod` route targeting
`{"kind":"builtin"}`.

Equivalent SuperAdmin reads (all need `Authorization: Bearer $AGENT_SUPER_ADMIN_BEARER`; these four write nothing —
the separate `operation_expectation` probe in `--check` reads the department family export, which records one
`platform.export` audit row):

```bash
curl -sS -H "Authorization: Bearer $AGENT_SUPER_ADMIN_BEARER" \
  "$AGENT_API_URL/api/platform/objects/image"
curl -sS -H "Authorization: Bearer $AGENT_SUPER_ADMIN_BEARER" \
  "$AGENT_API_URL/api/platform/operations?object=image"
curl -sS -H "Authorization: Bearer $AGENT_SUPER_ADMIN_BEARER" \
  "$AGENT_API_URL/api/platform/agent-roles?job=website_chat_agent"
curl -sS -H "Authorization: Bearer $AGENT_SUPER_ADMIN_BEARER" \
  "$AGENT_API_URL/api/platform/journeys/it_services?department=website_assistant"
```

Per-tenant job/route read (super_admin bearer + `X-Active-Tenant-Id`):

```bash
curl -sS -H "Authorization: Bearer $AGENT_SUPER_ADMIN_BEARER" \
  -H "X-Active-Tenant-Id: $TENANT" \
  "$AGENT_API_URL/api/jobs/website_chat/operations" \
  | jq '{ops: [.ops[] | select(.object == "image" and .verb == "generate")],
         routes: [.routes[] | select(.object == "image" and .verb == "generate")]}'
```

## 2. Apply the platform registration (idempotent)

`scripts/platform-image-generate.sh --apply` performs the six platform-level writes below, skipping anything
already present: the `image` object, the `image.generate` operation row, the activity object binding, the activity
operation expectation, the department `operation_expectation` row, and the assistant role grant. It verifies an
existing object's fields and operation metadata before skipping them (a partial object fails with the missing fields
instead of producing a later `unknown_field`). It does not write any per-tenant job route, tag a layer or cut a
release — the job route is tenant/job-scoped and is added in §2.6/§4 (by `--release`, or manually after adoption).
Each request is the documented SuperAdmin route; the JSON payloads are the same as in the script and in the test
`crates/agent-api/tests/image_generate_platform.rs`.

### 2.1 Create the `image` object in `base`

The object is required because `POST /api/platform/operations` refuses an unknown object, the operation's input and
output fields are validated against the object's fields, and `bindActivityObject` requires a canonical object.

```bash
curl -sS -X POST "$AGENT_API_URL/api/platform/objects" \
  -H "Authorization: Bearer $AGENT_SUPER_ADMIN_BEARER" \
  -H 'Content-Type: application/json' \
  -d '{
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
  }'
```

Answers 201 `{object, layer_key, rev}`; 409 `object_exists` when it already exists.

### 2.2 Create the `image.generate` operation in `base`

The metadata mirrors `runtime/catalog.rs` `builtin_defs` for `image.generate`:

- `side_effect: "W"` — it writes (attachment + message) and spends on the shared Jeveration GPU;
- `modality: "do"`; `identity_level: "0"` (public — the website visitor is anonymous);
- `idempotency: "key"` (a retry with the same step key never renders twice); `confirm_back: true`;
- `input_fields: ["prompt", "seed"]` — prompt 1..4000 characters, optional non-negative integer seed;
- `output_fields` — the attachment reference and render metadata the runner returns;
- `extra_errors` — the image-specific refusal codes (the generic write codes are derived by the catalogue).

`op_kind` must be `"standard"`: `POST /api/platform/operations` refuses `builtin` (the runtime operation remains a
built-in by operation key through `runtime::routes::builtin_family`; the stored `builtin: false` row is what the
existing `surface.show` and `knowledge.search` rows use).

```bash
curl -sS -X POST "$AGENT_API_URL/api/platform/operations" \
  -H "Authorization: Bearer $AGENT_SUPER_ADMIN_BEARER" \
  -H 'Content-Type: application/json' \
  -d '{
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
  }'
```

Answers 201 with the resolved head row (`key: "image.generate"`, `side_effect: "W"`, `identity_level: "0"`,
`pending: true` until tagged); 409 `operation_exists` when it already exists; 422 `unknown_object` before 2.1.

### 2.3 Bind the `image` object to the website activity

The activity is `orientation:site_faq` in `industry_dept/it_services/website_assistant`:

```bash
curl -sS -X PUT \
  "$AGENT_API_URL/api/platform/journeys/it_services/activities/orientation:site_faq/objects/image?department=website_assistant" \
  -H "Authorization: Bearer $AGENT_SUPER_ADMIN_BEARER" \
  -H 'Content-Type: application/json' \
  -d '{"role": "context", "fields": ["prompt", "seed"], "required_inputs": ["prompt"]}'
```

Answers 200 with the industry journey grid. 422 `unknown_object` before 2.1; 422 `unknown_field` if the fields are
not on the object.

### 2.4 Add the activity operation expectation

```bash
curl -sS -X PUT \
  "$AGENT_API_URL/api/platform/journeys/it_services/activities/orientation:site_faq/operations/image.generate?department=website_assistant" \
  -H "Authorization: Bearer $AGENT_SUPER_ADMIN_BEARER" \
  -H 'Content-Type: application/json' \
  -d '{"expectation": "O"}'
```

`"O"` = optional: the assistant may call it, but it is not required for the activity. It does **not** exempt the
operation from release readiness: `release/derive.rs` `operations()` collects every operation the activity lists
regardless of `required`, and `connectors/readiness.rs` `unrouted_prod` requires each to have a tested Production
route, so `image.generate@prod` must still be routed (§2.6). This updates the folded `activity` row in the department
layer — the source of the toolset's N2 expectations. Without this step a role grant alone is still refused with N2
("Not expected by this activity").

Then add the matching `operation_expectation` summary row at the same department layer (the reader in
`connectors/routes_store.rs` and the compile's folded expectations read these rows; the existing eight operations all
have one):

```bash
DEPT_ID=$(curl -sS -H "Authorization: Bearer $AGENT_SUPER_ADMIN_BEARER" \
  "$AGENT_API_URL/api/layers" \
  | jq -r '.items[] | select(.key == "industry_dept/it_services/website_assistant") | .id')

curl -sS -X POST "$AGENT_API_URL/api/layers/$DEPT_ID/rows" \
  -H "Authorization: Bearer $AGENT_SUPER_ADMIN_BEARER" \
  -H 'Content-Type: application/json' \
  -d '{"kind": "operation_expectation", "key": "image.generate", "op": "add",
       "fields": {"label": "image.generate", "summary": "optional"}}'
```

Answers 201; 409 `duplicate_add` when already present (the script treats that as present).

### 2.5 Grant `image.generate` to the assistant role

```bash
curl -sS -X POST "$AGENT_API_URL/api/platform/agent-roles/website_chat_agent/assistant/grants" \
  -H "Authorization: Bearer $AGENT_SUPER_ADMIN_BEARER" \
  -H 'Content-Type: application/json' \
  -d '{"op": "image.generate", "modalities": ["do"]}'
```

Answers 200 with the role view including the new grant. Refusals to resolve before retrying:

- 422 `unknown_operation` — step 2.2 is missing (or was written at a layer the catalogue does not resolve);
- 422 `exceeds_max_side_effect` — the assistant role's `max_side_effect` is below `W` (live is `W`);
- 409 `role_disabled` — the assistant platform role is disabled at the job's head;
- 409 `grant_exists` — already granted.

### 2.6 Route `image.generate@prod` to the builtin in each target job (per tenant)

Release readiness refuses a job whose activity operation has no stored `operation_route` row that runs on
Production: approve with `apply: true` answers 409 `release_not_ready` with a blocking item
`{"code": "route_not_ready", "subject": "image.generate@prod", "message": "Required operation image.generate has no
tested route on prod: ..."}`. The built-in default in `runtime/routes.rs` does not satisfy readiness; the job needs a
stored prod route whose target is `{"kind": "builtin"}`.

The route is job-scoped (super_admin bearer + `X-Active-Tenant-Id`; a super_admin holds every tenant role, including
`integrations_manager`, for this write). The operation must already be **expected** on the job's pinned tags — the
expectation comes from the new department and job tags, so `PUT` answers 404 `operation_not_expected` until the job's
pins adopt them (an `apply:false` adoption cut, §4 Recovery). `scripts/platform-image-generate.sh --release` does the
adoption and this PUT automatically:

```bash
curl -sS -X PUT \
  "$AGENT_API_URL/api/jobs/website_chat/operations/image.generate/routes/prod" \
  -H "Authorization: Bearer $AGENT_SUPER_ADMIN_BEARER" \
  -H "X-Active-Tenant-Id: $TENANT" \
  -H 'Content-Type: application/json' \
  -d '{"target": {"kind": "builtin"}}'
# 200 {"draft_rev": N, "previous_rev": N-1,
#      "route": {"object": "image", "verb": "generate", "variant": "*", "env": "prod",
#                "target": {"kind": "builtin"}, ...}}
```

Verify the route (and the expected operation) in the job:

```bash
curl -sS -H "Authorization: Bearer $AGENT_SUPER_ADMIN_BEARER" \
  -H "X-Active-Tenant-Id: $TENANT" \
  "$AGENT_API_URL/api/jobs/website_chat/operations" \
  | jq -e '.ops[] | select(.object == "image" and .verb == "generate")'
curl -sS -H "Authorization: Bearer $AGENT_SUPER_ADMIN_BEARER" \
  -H "X-Active-Tenant-Id: $TENANT" \
  "$AGENT_API_URL/api/jobs/website_chat/operations" \
  | jq -e '.routes[] | select(.object == "image" and .verb == "generate" and .env == "prod" and .target.kind == "builtin")'
scripts/platform-image-generate.sh --check --tenant "$TENANT:website_chat"
```

The route write is a job design write (`operation_route`, `draft_rev` bumps); the release cut snapshots it, so a
route added after a cut reaches Production only through the next cut/release.

## 3. Tag the layers (publish the untagged revisions)

A platform edit is an untagged revision until its family is tagged. The role grant in 2.5 writes an untagged
`agent_role` row in `job/website_chat_agent`; 2.1/2.2 write untagged rows in `base`; 2.3/2.4 write untagged rows in
`industry_dept/it_services/website_assistant`. Tag in this order so the job tag's stack records the new base and
department tags:

```bash
scripts/platform-image-generate.sh --tag
```

Equivalently:

```bash
for slug in base industry_dept.it_services.website_assistant job.website_chat_agent; do
  curl -sS -X POST "$AGENT_API_URL/api/platform/templates/$slug/tags" \
    -H "Authorization: Bearer $AGENT_SUPER_ADMIN_BEARER" \
    -H 'Content-Type: application/json' \
    -d '{"note": "image.generate platform registration"}'
done
```

Each POST answers 201 with the new `TemplateTag`; 409 `nothing_to_tag` means the family's current rows are already in
its latest tag; 422 `validation_red` means an open generator run on that family has red findings — resolve or close
the run first. Tagging publishes **every** untagged revision in the family, so inspect pending drafts
(`GET /api/platform/templates`) before running `--tag` if others are editing the same layers.

On the live platform measured 2026-12-21 this produces `base@v32`,
`industry_dept/it_services/website_assistant@v22`, `job/website_chat_agent@v17`; the 2026-12-22 registration tagged
`base@v33`, `industry_dept/it_services/website_assistant@v22`, `job/website_chat_agent@v17` (read the actual version
from the 201 response).

## 4. Cut and apply the release for each tenant

The cut's `adopt_pins` adopts the newest job-layer tag and reconciles the job's pins to its selection hierarchy
(base + industry + selected department + job), so the release compiles the new base tag (`base@v33` in the
2026-12-22 run), `industry@v2`, `website_assistant@v22`, `job/website_chat_agent@v17`.

For each tenant whose job pins `job/website_chat_agent` (§ Scope):

0. Check and enable the per-job assistant switch. The platform `agent_role.enabled` row alone does not make the
   assistant effective: the job also needs `job_agent_role_setting.enabled = true` (`job_design/toolset.rs`
   `RoleSettings::enabled` is platform ∧ job; `toolsets/overview` shows the toolset row effective only when both are
   on). Read `GET /api/jobs/<job>/toolsets` as the super_admin in the tenant and look for the `role: "assistant"` entry
   with `enabled_job: true`; if it is false, enable it (a draft design write that the cut below publishes):

   ```bash
   curl -sS -H "Authorization: Bearer $AGENT_SUPER_ADMIN_BEARER" \
     -H "X-Active-Tenant-Id: $TENANT" "$AGENT_API_URL/api/jobs/website_chat/toolsets"
   curl -sS -X PUT "$AGENT_API_URL/api/jobs/website_chat/toolsets/assistant/enabled" \
     -H "Authorization: Bearer $AGENT_SUPER_ADMIN_BEARER" \
     -H "X-Active-Tenant-Id: $TENANT" \
     -H 'Content-Type: application/json' \
     -d '{"enabled": true}'
   ```

   Measured live 2026-12-21 the site website jobs (`website_chat` on nonagentic.ai; the legacy
   NonAgentic tenant `abc57b6f-2ef5-4dbd-b96a-a4e4c88cc441` and its `website_chat` /
   `website_chat_validator` jobs are archived and not a release target) hold `enabled = t`; always
   verify on the day. `scripts/platform-image-generate.sh --release` performs this check/enable
   before cutting.

1. Read the current selection timestamp (required by the cut's optimistic check):

   ```bash
   curl -sS -H "Authorization: Bearer $AGENT_SUPER_ADMIN_BEARER" \
     -H "X-Active-Tenant-Id: $TENANT" \
     "$AGENT_API_URL/api/jobs/website_chat/target"
   # use .selection_updated_at in the next body
   ```

2. Ensure the `image.generate@prod` route targets `{"kind": "builtin"}` (§2.6). Check it with
   `GET /api/jobs/website_chat/operations`. If the `PUT` answers 404 `operation_not_expected`, the job's draft pins
   do not include the new tags yet: queue an adoption-only cut (`apply:false`, no publish gate) so `jobs.pins` adopt
   them, then repeat the PUT:

   ```bash
   curl -sS -X POST "$AGENT_API_URL/api/jobs/website_chat/releases" \
     -H "Authorization: Bearer $AGENT_SUPER_ADMIN_BEARER" \
     -H "X-Active-Tenant-Id: $TENANT" \
     -H 'Content-Type: application/json' \
     -d '{"apply": false, "selection_seen_at": "<target.selection_updated_at or null>",
          "adopt_pins": ["job/website_chat_agent"]}'
   # 202 {"cut": {"id": "<cut-id>", "state": "queued", "created": true}}
   ```

   That adoption cut succeeds without the publish gate (no route needed yet), moves `jobs.pins` to the new tags and
   creates an unapplied release whose snapshot predates the route — do not apply it. After the route PUT succeeds,
   continue to step 3 without `adopt_pins`.

3. Queue the final cut with `apply: true`. Send `adopt_pins: ["job/website_chat_agent"]` **only** if step 2 did not
   already adopt the new pins (a job already pinning the newest job-layer tag fails the cut with
   `error.code: "nothing_to_adopt"`, not a POST 409; re-queue without `adopt_pins`):

   ```bash
   curl -sS -X POST "$AGENT_API_URL/api/jobs/website_chat/releases" \
     -H "Authorization: Bearer $AGENT_SUPER_ADMIN_BEARER" \
     -H "X-Active-Tenant-Id: $TENANT" \
     -H 'Content-Type: application/json' \
     -d '{"apply": true, "selection_seen_at": "<target.selection_updated_at or null>"}'
   # add "adopt_pins": ["job/website_chat_agent"] only when step 2 did not adopt the pins
   # 202 {"cut": {"id": "<cut-id>", "state": "queued", "created": true}}
   ```

4. Poll until the cut is terminal:

   ```bash
   curl -sS -H "Authorization: Bearer $AGENT_SUPER_ADMIN_BEARER" \
     -H "X-Active-Tenant-Id: $TENANT" \
     "$AGENT_API_URL/api/jobs/website_chat/releases/cuts/<cut-id>"
   ```

   `state` becomes `succeeded` with `result.release` and `result.applied`, or `failed` with `error`
   (`bundle_incomplete`/`compile_failed`/`violations` name the blocking item; `release_not_ready` carries
   `error.blocking[]` — fix the platform row or route, do not bypass the gate). A `409 nothing_to_publish` means the
   job already runs a release with this exact hash and pins; verify the job's pins below. If `apply: true` did not
   apply (or you cut without it), POST `.../api/jobs/website_chat/releases/<release_id>/apply`.

`scripts/platform-image-generate.sh --release <tenant-uuid>:website_chat` performs steps 0–4: it checks/ensures the
`image.generate@prod` builtin route (running the `apply:false` adoption cut when the route PUT answers
`operation_not_expected`), queues the final `apply:true` cut without `adopt_pins` once pins were adopted (retrying a
failed `nothing_to_adopt` cut once without `adopt_pins`), prints every blocking item on `release_not_ready` and
repairs a missing `image.generate` route once, and prints the job's resulting template, current release and pins (the
legacy NonAgentic tenant `abc57b6f-2ef5-4dbd-b96a-a4e4c88cc441` and its
`website_chat`/`website_chat_validator` jobs are archived and are never released):

```bash
scripts/platform-image-generate.sh \
  --release 01a27d3f-14d0-7071-9340-623d880bb12a:website_chat
```

### Recovery — first release fails `release_not_ready` (missing route)

Live 2026-12-22: tagging produced `base@v33`, `industry_dept/it_services/website_assistant@v22`,
`job/website_chat_agent@v17`; the first `--release` (queued `apply:true` with `adopt_pins`) failed
`release_not_ready` with blocking `route_not_ready` on `image.generate@prod`. That failure rolls back the whole cut
transaction, including the pin adoption: the tags exist, but the job still pins the old stack and has no route.
`PUT .../routes/prod` alone then answers 404 `operation_not_expected`, because the expectation is not on the job's
old pins. Recovery:

1. Queue an adoption-only cut with `apply:false` and `adopt_pins: ["job/website_chat_agent"]` (step 2 above): it
   succeeds without the publish gate, moves `jobs.pins` to the new tags and creates an unapplied release (e.g.
   `cfg-2026-12-22.2`, `result.applied: false`). Do not apply it — its snapshot predates the route and apply would
   re-run the publish gate over that stored design and fail `release_not_ready` again.
2. PUT the prod route now that the operation is expected:
   `PUT /api/jobs/website_chat/operations/image.generate/routes/prod` with `{"target": {"kind": "builtin"}}`, then
   verify with `GET /api/jobs/website_chat/operations` and `--check --tenant` (§2.6).
3. Re-release with `apply: true` **without** `adopt_pins` (pins are already adopted). The new cut snapshots the route,
   mints a new release and applies it. If `adopt_pins` is still sent, the cut fails `nothing_to_adopt`; re-queue
   without it.

`--release` automates this path: the route PUT before the cut triggers the `apply:false` adoption cut on
`operation_not_expected`, retries the PUT, then runs the final `apply:true` cut without `adopt_pins`; a
`release_not_ready` cut prints its blocking items and repairs a missing `image.generate` route once.

## 5. Verify

Platform side (super_admin bearer, no tenant header):

```bash
scripts/platform-image-generate.sh --check
```

- `GET /api/platform/operations?object=image` lists `image.generate` with `side_effect: "W"`, `modality: "do"`,
  `identity_level: "0"`, inputs `prompt`/`seed`.
- `GET /api/platform/agent-roles?job=website_chat_agent` lists the `assistant` role with a grant
  `{"object": "image", "verb": "generate", "variant": null, "modalities": ["do"]}`.
- `GET /api/platform/journeys/it_services?department=website_assistant` shows `orientation:site_faq` with object
  `image` bound and operation `image.generate` (`required: false`).

Per tenant (super_admin bearer + `X-Active-Tenant-Id`):

```bash
curl -sS -H "Authorization: Bearer $AGENT_SUPER_ADMIN_BEARER" \
  -H "X-Active-Tenant-Id: $TENANT" "$AGENT_API_URL/api/jobs/website_chat"
# pins include base@v33, industry_dept/it_services/website_assistant@v22, job/website_chat_agent@v17;
# template is job/website_chat_agent@v17 and current_release.id changed.

curl -sS -H "Authorization: Bearer $AGENT_SUPER_ADMIN_BEARER" \
  -H "X-Active-Tenant-Id: $TENANT" \
  "$AGENT_API_URL/api/jobs/website_chat/operations" \
  | jq -e '.routes[] | select(.object == "image" and .verb == "generate" and .env == "prod" and .target.kind == "builtin")'
# prints the prod route row (target {"kind":"builtin"})

scripts/platform-image-generate.sh --check \
  --tenant 01a27d3f-14d0-7071-9340-623d880bb12a:website_chat

curl -sS -H "Authorization: Bearer $AGENT_SUPER_ADMIN_BEARER" \
  -H "X-Active-Tenant-Id: $TENANT" \
  "$AGENT_API_URL/api/jobs/website_chat/toolsets/overview?env=prod"
```

In the `toolsets/overview` response find the `role: "assistant"`, `activity: "orientation:site_faq"` toolset: it has
`role_enabled: true` (the platform role and the job's assistant switch are both on) and the `image.generate` row has
`expected` (`O`), `granted: true`, `effective: true`, `reason: null` and a `builtin` route. If `role_enabled` is
false, re-check step 0's `job_agent_role_setting.enabled` and confirm the release that was applied included it
(enable before the cut, or cut again after enabling).

The end-to-end image turn additionally requires the Conveyor side (the `media.jeveration_text_to_image` action and
the `jeveration` service endpoint on the tenant) and is outside this platform registration.

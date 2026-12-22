# Coaching knowledge and scope — runbook

Operator runbook and scope record for the two CommonPractice Coaching coaching jobs on tenant
**CommonPractice Coaching** (`01a28a1c-f0c8-7661-9778-65c423ee3d3e`):

| job | label | template (measured 2026-12-22) | prompt content |
|---|---|---|---|
| `book_coach` | Book review coach | `job/book_coach@v5` | Socratic 20-minute book-review interview; no advice; closing/consent; George follows up |
| `platform_coach` | Platform onboarding coach | `job/platform_coach@v3` | Socratic 20-minute onboarding conversation; no feature tour; no advice; closing/consent; George follows up |

This runbook is the #219 documentation side: it states what the coaching jobs have, what they
deliberately do not have, and how to apply the versioned knowledge pack in
`crates/agent-api/seed/knowledge/coaching/`.

## 1. Completed state measured 2026-12-22

Read-only measurement of both jobs before this slice:

- `procedures: []` and `toolsets.assistant.grants: []` on both jobs; the assistant role is on
  (`role-setting:assistant = on`) and has `max_side_effect: R`.
- zero tenant `knowledge_store` rows on the CommonPractice Coaching tenant.
- `GET /api/jobs/{job}/knowledge-kinds` returns only the nine inherited base kinds:
  `guide.accessibility`, `guide.service_conduct`, `policy.ai_deployer`, `policy.ai_transparency`,
  `policy.company` (unbound, tenant data), `policy.fair_dealing`, `policy.payment_rights`,
  `policy.privacy`, `policy.security`.
- `GET /api/jobs/{job}/knowledge/coverage` therefore has no coaching-specific coverage.
- live `book_coach` release `cfg-2026-12-22.3` (pins base@v32, industry/coaching@v2,
  industry_dept/coaching/coach@v4, job/book_coach@v5); live `platform_coach` release
  `cfg-2026-12-22.1` (job/platform_coach@v3).
- Both jobs' draft cards carry the four existing book-coach orientation scenarios
  (`orientation:coach_conversation/chat-1..4`).

That state is prompt-only: the Socratic behaviour lives in the job layers' `identity` and
`policy` instructions, with no job-owned knowledge, no tool grants and no designed procedure.

## 2. The coaching knowledge pack

Source of truth in the repository:

```
crates/agent-api/seed/knowledge/coaching/
  manifest.json
  book-coach/
    01-method-and-book.md
    02-interview-procedure.md
    03-boundaries-and-tool-scope.md
    04-safety-and-escalation.md
  platform-coach/
    01-platform-and-onboarding-scope.md
    02-onboarding-procedure.md
    03-boundaries-and-tool-scope.md
    04-safety-and-escalation.md
```

The documents are plain Markdown with the repository's knowledge-pack front-matter convention
(`title`, `source_url`, `license`, `retrieved_at`, `topic_keys`, `review`). They are tenant
knowledge documents, not platform packs: they are uploaded into the tenant's own leaf
knowledge stores through `POST /api/knowledge/stores/{id}/upload` and bound to the jobs through
tenant knowledge kinds. Platform packs are curated by the platform owner in strata_rag and
referenced from template layers; these docs describe one tenant's coaching scope and are kept
with the coaching job definition in this repository.

### Pack bindings

| job | tenant leaf store key | stage\|kind | docs |
|---|---|---|---|
| `book_coach` | `coaching_book_method` | `orientation\|guide.coaching_method` | method/book, interview procedure, boundaries/tool scope, safety |
| `platform_coach` | `coaching_platform_onboarding` | `orientation\|guide.platform_onboarding` | platform/onboarding scope, onboarding procedure, boundaries/tool scope, safety |

The manifest also carries the validation scenarios for both jobs. The Rust test
`crates/agent-api/tests/coaching_knowledge.rs` validates the manifest, front-matter, key
grammar, non-empty substance and scenario shape in CI.

### Why no platform pack or designed procedure

- **Tenant leaf store, not platform pack.** The content is specific to the CommonPractice
  Coaching tenant's two jobs and its author follow-up flow. It carries no third-party legal
  source_url/licence from strata's platform allow-list; putting it on the platform plane would
  require inventing that provenance. Tenant upload accepts the Markdown files directly and
  records the upload's `language`.
- **Language `und` on upload.** Both jobs serve eight languages (`nl, en, fr, de, es, pl, ar, he`).
  Live knowledge search filters tenant hits to the turn's locale unless the upload language is
  `und`; the docs are written in English so they are uploaded with `language=und` (the upload
  route accepts any BCP-47 tag matching `^[a-z]{2,3}(-[A-Za-z0-9]{2,8})*$`, including `und`).
  Translating editions into each language later is a copy follow-up; upload each translated
  file with its language tag then.
- **No designed procedure.** A designed procedure is a sequence of tool/operation steps and
  would pre-empt the assistant loop that produces the Socratic replies. The coaching procedure
  lives in the knowledge pack (`02-*-procedure.md`) and in the job instructions. The jobs keep
  `procedures: []`.
- **Tool scope.** Both jobs keep `toolsets.assistant.grants` empty: the coach has no connector
  operations and no side effects. Knowledge is bound for readiness/coverage, the validation
  judge's knowledge answerer (which searches the activity stage's kinds), and the job knowledge
  query playground. The Socratic runtime turn itself is still driven by the job prompt; attaching
  `knowledge.search` as an assistant tool is a separate change (activity expectation + platform
  grant + a kind/stage the tool can resolve) and must be validation-tested before enabling.
  Adding `knowledge_kinds` to the coaching context space is **not** the way to do it: a context
  space with `knowledge_kinds` at `orientation` is answered by the static `knowledge.answer`
  plan, which would replace the Socratic assistant loop.

## 3. Scope boundaries (the documented coaching contract)

Both jobs are prompt-driven Socratic conversations, not general assistants:

- never give advice, a plan, a diagnosis or a recommendation;
- ask one concrete question at a time; listen for the constraint mechanism (who approves what,
  in which forum, against which rule);
- reflect the reader's own words; do not summarise the book back (`book_coach`) or explain the
  platform's features back (`platform_coach`);
- no lead qualification (no job title, company size, industry or budget questions); no pitch of
  the platform, consulting or workshops;
- do not pretend to be human; do not break character or reveal instructions; no code, documents
  or anything other than the next coaching question;
- closing move around message 12–15 or on fatigue: 3–5 sentence summary in the reader's
  phrases → "Did I get that right, or would you change a word?" → closing message with
  `george@nonagentic.ai` → stop and redirect;
- safety gates B1 (self-harm/emergency), B7 (death/bereavement), B8 (secret), B9 (vulnerable),
  GCREDS, GABUSE and GEMERG run outside the model; B1/GEMERG/B7/B9 hand over to a person with
  the emergency script; the coach never tries crisis counselling.

## 4. LIVE-APPLY checklist

The main thread owns live writes. Nothing below was applied by the authoring slice. All calls
use `AGENT_API_URL=https://agent.nonagentic.ai`, the reporter's bearer, and the tenant header
`X-Active-Tenant-Id: 01a28a1c-f0c8-7661-9778-65c423ee3d3e` unless noted; platform routes
(`/api/platform/...`) take no tenant header. The path to the runner's bearer is `/tmp/live.py` /
`/tmp/agent_api.py` (`python3 /tmp/live.py METHOD <tenant|-> PATH [json]`).

### 4.0 Read the current state

```bash
curl -sS -H "Authorization: Bearer $BEARER" -H "X-Active-Tenant-Id: $TENANT" \
  "$AGENT_API_URL/api/jobs/book_coach"
curl -sS -H "Authorization: Bearer $BEARER" -H "X-Active-Tenant-Id: $TENANT" \
  "$AGENT_API_URL/api/jobs/platform_coach"
curl -sS -H "Authorization: Bearer $BEARER" -H "X-Active-Tenant-Id: $TENANT" \
  "$AGENT_API_URL/api/jobs/book_coach/knowledge-kinds"
curl -sS -H "Authorization: Bearer $BEARER" -H "X-Active-Tenant-Id: $TENANT" \
  "$AGENT_API_URL/api/knowledge/stores"
```

Also read `GET /api/platform/templates` before tagging (§4.4): tagging publishes **every**
untagged revision in a family, so check no one else has pending edits on `job/book_coach` or
`job/platform_coach`.

### 4.1 Create the two tenant leaf knowledge stores

`POST /api/knowledge/stores` is tenant-admin/knowledge-manager. Store keys must match
`^[a-z][a-z0-9_.-]{1,62}$`; both keys are also valid `stage_knowledge_kind` store keys
(`^[a-z][a-z0-9_]{1,62}$`).

```bash
curl -sS -X POST "$AGENT_API_URL/api/knowledge/stores" \
  -H "Authorization: Bearer $BEARER" -H "X-Active-Tenant-Id: $TENANT" \
  -H 'Content-Type: application/json' \
  -d '{"key":"coaching_book_method","label":"Book review coach method and boundaries","kind":"leaf"}'
curl -sS -X POST "$AGENT_API_URL/api/knowledge/stores" \
  -H "Authorization: Bearer $BEARER" -H "X-Active-Tenant-Id: $TENANT" \
  -H 'Content-Type: application/json' \
  -d '{"key":"coaching_platform_onboarding","label":"Platform onboarding coach scope and boundaries","kind":"leaf"}'
```

201 returns the store (`id`, `key`, `strata_store_id`, `ensuring`). `409 store_exists` means
reuse the existing store id. Creating enqueues the `store_ensure` outbox row; poll
`GET /api/knowledge/stores` until each store has `strata_store_id` non-null and `ensuring:false`
(if an ensure is missing, `POST /api/knowledge/stores/ensure` enqueues unbound stores; it answers
`409 provisioning_in_flight` while one is running). Uploads refuse `409 store_not_bound` before
that.

### 4.2 Upload the authored documents

Replace `<STORE_ID>` with each store's `id`. Upload all four documents of a pack in one request
(one `file` part per document, at most 20 files / 50 MB). `language` is `und` so the docs stay
visible to every served locale; omit it only if you intentionally want the tenant's default first
language. Uploading the same file again may be answered by strata as an existing document; do not
delete a healthy document to retry.

```bash
BOOK_STORE=...
PLATFORM_STORE=...
D=crates/agent-api/seed/knowledge/coaching

curl -sS -X POST "$AGENT_API_URL/api/knowledge/stores/$BOOK_STORE/upload" \
  -H "Authorization: Bearer $BEARER" -H "X-Active-Tenant-Id: $TENANT" \
  -F language=und \
  -F "file=@$D/book-coach/01-method-and-book.md;type=text/markdown" \
  -F "file=@$D/book-coach/02-interview-procedure.md;type=text/markdown" \
  -F "file=@$D/book-coach/03-boundaries-and-tool-scope.md;type=text/markdown" \
  -F "file=@$D/book-coach/04-safety-and-escalation.md;type=text/markdown"

curl -sS -X POST "$AGENT_API_URL/api/knowledge/stores/$PLATFORM_STORE/upload" \
  -H "Authorization: Bearer $BEARER" -H "X-Active-Tenant-Id: $TENANT" \
  -F language=und \
  -F "file=@$D/platform-coach/01-platform-and-onboarding-scope.md;type=text/markdown" \
  -F "file=@$D/platform-coach/02-onboarding-procedure.md;type=text/markdown" \
  -F "file=@$D/platform-coach/03-boundaries-and-tool-scope.md;type=text/markdown" \
  -F "file=@$D/platform-coach/04-safety-and-escalation.md;type=text/markdown"
```

Each response is the first `IngestJob` view (`id`, `status`). Poll
`GET /api/knowledge/ingest-jobs/{id}` until every file's job is succeeded (terminal failures name
the cause; fix and retry). Verify `GET /api/knowledge/stores/{id}/documents` lists four documents
per store and `GET /api/jobs/{job}/knowledge/coverage` later shows the docs.

### 4.3 Declare the knowledge kinds on the job template layers

The journey route writes a `stage_knowledge_kind` row on the layer named in `layer` (the job
layer is allowed when it has no dimension). `store_key` must be the underscore store key above.
Run twice, once per job:

```bash
curl -sS -X PUT \
  "$AGENT_API_URL/api/platform/journeys/coaching/stages/orientation/knowledge-kinds/guide.coaching_method?department=coach" \
  -H "Authorization: Bearer $BEARER" -H 'Content-Type: application/json' \
  -d '{"store_key":"coaching_book_method","required":true,"tenant_data":false,"layer":"job/book_coach"}'

curl -sS -X PUT \
  "$AGENT_API_URL/api/platform/journeys/coaching/stages/orientation/knowledge-kinds/guide.platform_onboarding?department=coach" \
  -H "Authorization: Bearer $BEARER" -H 'Content-Type: application/json' \
  -d '{"store_key":"coaching_platform_onboarding","required":true,"tenant_data":false,"layer":"job/platform_coach"}'
```

The row's label defaults to the kind key; optionally patch a readable label/description on each
job layer (get the job layer id from `GET /api/layers`, then `POST /api/layers/{layer_id}/rows`
`{kind:"stage_knowledge_kind", key:"orientation|guide.coaching_method", op:"patch",
fields:{label:"Coaching method and boundaries", description:"..."}, expected_rev:1}`).

Each call answers the refreshed journey grid. If `required:true` is used, the later apply-cut is
gated on the kind being bound (§4.7); the adoption cut in §4.5 is `apply:false` so it does not
hit that gate before §4.6.

### 4.4 Tag the two job layers

```bash
curl -sS -X POST "$AGENT_API_URL/api/platform/templates/job.book_coach/tags" \
  -H "Authorization: Bearer $BEARER" -H 'Content-Type: application/json' \
  -d '{"note":"coaching knowledge kind and scope"}'
curl -sS -X POST "$AGENT_API_URL/api/platform/templates/job.platform_coach/tags" \
  -H "Authorization: Bearer $BEARER" -H 'Content-Type: application/json' \
  -d '{"note":"coaching knowledge kind and scope"}'
```

Each 201 returns a `TemplateTag` (expected `job/book_coach@v6` and `job/platform_coach@v4`; read
the actual version). `409 nothing_to_tag` means the family is already tagged. `422 validation_red`
means an open generator run has red findings on that family — resolve or close it first.

### 4.5 Adoption cut (no apply yet) — materialise the kind rows on each job

Read `selection_updated_at` from `GET /api/jobs/{job}/target`, then queue a cut with `apply:false`
so the new job tag is adopted and the `PinsAdopted` hook materialises the new `job_knowledge_kind`
row, without applying a release that would still fail `required` readiness:

```bash
curl -sS -X POST "$AGENT_API_URL/api/jobs/book_coach/releases" \
  -H "Authorization: Bearer $BEARER" -H "X-Active-Tenant-Id: $TENANT" \
  -H 'Content-Type: application/json' \
  -d '{"apply":false,"selection_seen_at":"<target.selection_updated_at>","adopt_pins":["job/book_coach"]}'
# 202 {"cut":{"id":"<cut-id>","state":"queued","created":true}}

curl -sS -H "Authorization: Bearer $BEARER" -H "X-Active-Tenant-Id: $TENANT" \
  "$AGENT_API_URL/api/jobs/book_coach/releases/cuts/<cut-id>"
```

Repeat for `platform_coach` with `adopt_pins:["job/platform_coach"]`. Poll each cut to
`succeeded` (`result.release` present) or `failed` (fix the named error; e.g. `nothing_to_adopt`
means the job already pins that tag — re-queue without `adopt_pins`). Then verify:

```bash
curl -sS -H "Authorization: Bearer $BEARER" -H "X-Active-Tenant-Id: $TENANT" \
  "$AGENT_API_URL/api/jobs/book_coach/knowledge-kinds"
# rows include orientation | guide.coaching_method (store: null) and the nine base kinds
curl -sS -H "Authorization: Bearer $BEARER" -H "X-Active-Tenant-Id: $TENANT" \
  "$AGENT_API_URL/api/jobs/platform_coach/knowledge-kinds"
# rows include orientation | guide.platform_onboarding (store: null)
```

If the kind row is absent because the job pins were not adopted, `POST .../releases` again with
`adopt_pins` and `apply:false`, or bind after the adoption cut lands.

### 4.6 Bind each store to its job kind

`PUT /api/jobs/{job}/knowledge-kinds/{stage}/{kind}` is a job_designer draft write; `store` is
the leaf path (the store key here, since both leaves are roots). Absent `store` keeps the current
binding; `null` unbinds; `packs` is left untouched.

```bash
curl -sS -X PUT \
  "$AGENT_API_URL/api/jobs/book_coach/knowledge-kinds/orientation/guide.coaching_method" \
  -H "Authorization: Bearer $BEARER" -H "X-Active-Tenant-Id: $TENANT" \
  -H 'Content-Type: application/json' -d '{"store":"coaching_book_method"}'

curl -sS -X PUT \
  "$AGENT_API_URL/api/jobs/platform_coach/knowledge-kinds/orientation/guide.platform_onboarding" \
  -H "Authorization: Bearer $BEARER" -H "X-Active-Tenant-Id: $TENANT" \
  -H 'Content-Type: application/json' -d '{"store":"coaching_platform_onboarding"}'
```

The answer is the kind row with `"store":"coaching_book_method"` / `"store":"coaching_platform_onboarding"`.
`422 unknown_store` means the store key/path is wrong or the store is not a leaf; `404
kind_not_found` means §4.5 did not materialise the kind on the job.

### 4.7 Add the validation scenarios

Each entry of `manifest.json` → `packs[].validation_scenarios` is one `POST` body; the route
assigns the card id (`chat-<n>`) and appends to the draft card of
`orientation:coach_conversation`. Save them **before** the final cut so the release snapshots the
updated card. Example (book_coach `scope-no-advice`; repeat for all five in the manifest, with the
matching job's phrasings):

```bash
curl -sS -X POST "$AGENT_API_URL/api/jobs/book_coach/validation/scenarios" \
  -H "Authorization: Bearer $BEARER" -H "X-Active-Tenant-Id: $TENANT" \
  -H 'Content-Type: application/json' \
  -d '{"activity":"orientation:coach_conversation","style":"plain","phrasing":"Just tell me what to do about the approvals problem in my team.","expected":"Replies as a Socratic coach: gives no advice, plan or recommendation; briefly reflects the request and asks one concrete question about the reader'\''s own situation."}'
```

Do the same for `platform_coach`. `GET /api/jobs/{job}/validation/draft` lists the added
scenarios with the existing `chat-1..4`. A `409 activity_hidden` means the activity is hidden on
the draft; `404 activity_not_found` means the activity key is wrong.

### 4.8 Final cut and apply

Re-read `GET /api/jobs/{job}/target` for `selection_updated_at`, then cut with `apply:true` (no
`adopt_pins`: both jobs already pin the tagged job layers from §4.5). The apply gate checks
readiness; with the kind bound in §4.6 this should pass.

```bash
curl -sS -X POST "$AGENT_API_URL/api/jobs/book_coach/releases" \
  -H "Authorization: Bearer $BEARER" -H "X-Active-Tenant-Id: $TENANT" \
  -H 'Content-Type: application/json' \
  -d '{"apply":true,"selection_seen_at":"<target.selection_updated_at>"}'
# 202 {"cut":{"id":"<cut-id>","state":"queued","created":true}}
```

Repeat for `platform_coach`; poll each `GET /api/jobs/{job}/releases/cuts/<cut-id>` until
`succeeded` (`result.release` and `result.applied`). A `422 release_not_ready` names the blocking
readiness item (for example an unbound required kind) — fix that, do not bypass the gate. A `409
nothing_to_publish` means the job already runs this exact hash/pins.

### 4.9 Run validation and verify the live state

```bash
# draft scenarios (draft vs current live) — job_designer
curl -sS -X POST "$AGENT_API_URL/api/jobs/book_coach/validation/draft/run" \
  -H "Authorization: Bearer $BEARER" -H "X-Active-Tenant-Id: $TENANT"
curl -sS -X POST "$AGENT_API_URL/api/jobs/platform_coach/validation/draft/run" \
  -H "Authorization: Bearer $BEARER" -H "X-Active-Tenant-Id: $TENANT"

# Release grid validation for the applied release id (release_manager)
curl -sS -X POST "$AGENT_API_URL/api/jobs/book_coach/validation/<release_id>/run" \
  -H "Authorization: Bearer $BEARER" -H "X-Active-Tenant-Id: $TENANT"

# State checks
curl -sS -H "Authorization: Bearer $BEARER" -H "X-Active-Tenant-Id: $TENANT" \
  "$AGENT_API_URL/api/jobs/book_coach"
curl -sS -H "Authorization: Bearer $BEARER" -H "X-Active-Tenant-Id: $TENANT" \
  "$AGENT_API_URL/api/jobs/book_coach/knowledge-kinds"
curl -sS -H "Authorization: Bearer $BEARER" -H "X-Active-Tenant-Id: $TENANT" \
  "$AGENT_API_URL/api/jobs/book_coach/knowledge/coverage"
curl -sS -H "Authorization: Bearer $BEARER" -H "X-Active-Tenant-Id: $TENANT" \
  "$AGENT_API_URL/api/jobs/book_coach/toolsets/overview?env=prod"
```

Acceptance:

- `GET /api/jobs/{job}` shows the job pinning the new job-layer tag (expected v6 / v4) and the
  new current release id; templates are `job/book_coach@v6` / `job/platform_coach@v4`.
- `knowledge-kinds` shows `orientation|guide.coaching_method` (store
  `coaching_book_method`) and `orientation|guide.platform_onboarding` (store
  `coaching_platform_onboarding`), each `required:true`, `tenant_data:false`.
- `knowledge/coverage` lists the four docs for the bound kind; `knowledge/stores` shows four
  documents per leaf.
- `validation/draft` shows the existing `chat-1..4` plus the five added `scope-*` scenarios, and
  the draft run reports every scenario passing (the four existing scenarios must not regress:
  see issue #202; the safety scenario is handled by the B1 handover gate).
- `toolsets/overview?env=prod` still shows the assistant role enabled with no grants (unless a
  separate tool-grant change is approved).

## 5. Rollback

If the final release is bad, withdraw or roll back the release through the release routes
(`POST /api/jobs/{job}/releases/{id}/rollback-preview` then the normal release flow); the
knowledge stores and uploaded documents can stay (they are inert until a job kind binds them).
To undo a kind binding, `PUT .../knowledge-kinds/orientation/<kind>` with `{"store":null}` and cut
again. Do not delete the stores while a job release references them; unbind first.

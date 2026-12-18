# Job Authoring Assistant — design

Delivery item for `nonagenticai/agent`. Lane `lane/job-authoring-assistant` (local worktree
`.worktrees/job-authoring-assistant`, no push/PR until the owner says so).
Owner request 2026-12-17 (verbatim below). Implemented from 2026-12-17 across sessions, one local
compile per session.

## 1. Owner request (verbatim, 2026-12-17)

> i want you to design the following feature for the agent platform. In order to help (new) tenants define
> agent jobs, i want to introduce an agent inside the ui that can assist/augment the tenant to create jobs
> and the tenant(admin) can request this via chat and can share files in the chat (any filetype strata_ingest
> can consume) and then the AI agent can analyze the provided request and files to decide what job in which
> industry and department that is and can then use the platform's knowledge (industry and platform axis) to
> select reusable data and configuration and synthesize that with the provided data to fully configure a whole
> job/agent for that tenant. but more imporantly it should ask the tenant questions where it has doubt, and
> provide suggestions for configurations and analyze already configured job/agents and recommend splitting or
> combining job/agents.
>
> i want you to draft the design and include my message above in your design document

## 2. Context and intent

A new tenant lands on the platform with an empty job list, an `unassigned` industry (`tenants.industry`) and a
blank company profile. Today a job is either a tagged template (`POST /api/jobs {template}`, D123) or a blank
job (`POST /api/jobs {key, label, industry, departments[]}`, D128) that the admin must already know how to
scope, followed by hand configuration across ~20 design pages (`admin/jobs/[job]/*`, each write a D54 draft).

The gap is **deciding what the job is** and knowing which platform material applies: the layer hierarchy
(base → profile → industry → industry_dept → job, with region sub-layers), the business-model axes
(`axis`/`axis_value`/`axis_rule`), the journey grid, tagged job templates, platform knowledge packs pinned
per stage × knowledge kind, and the P18 generator. The assistant reaches that material by conversation: the
admin talks, hands over files, and gets a proposed job — and, more importantly, is **asked where the
assistant is unsure** and gets **advice when existing jobs overlap**.

## 3. Ground truth the design builds on

| Area | Existing code |
|---|---|
| Job / selection / layers / axes | `crates/agent-model/src/{compile.rs,layer.rs,axis.rs}`; `migrations/0033_jobs_templates.sql`, `0047_job_design.sql`, `0042_platform_vocab.sql`; `routes/jobs.rs`, `routes/release/target.rs`, `tenant_profile.rs` |
| D54 draft track | `design::track` (`design/track.rs`, 31 kinds in `design/mod.rs`), `job.draft_change` audit, `draft_rev`; `tests/design_antidrift.rs` forbids design-table writes outside `track` |
| Generator (P18) | `generator/{llm.rs,prompts.rs,drive.rs,package.rs}`; `migrations/0171_generator.sql`; tenant runs need `job_id` + job draft; prompts end with `generator/prompts/_contract.md` (KYC rule) |
| Knowledge / packs | `knowledge/{kinds.rs,readiness.rs,stores.rs,runs.rs}`, `knowledge/packs/`, `routes/knowledge_kinds.rs`, `strata/{ingest.rs,rag.rs}`; `INGESTIBLE` = 28 extensions (`knowledge/runs.rs:64`) |
| Upload routes | `routes/knowledge.rs` (`UPLOAD_TYPES` 7, 20 files, 50 MiB); conversation attachments 4 types (`attachments/validate.rs`) — both unchanged |
| LLM providers | `providers/llm.rs` (`Use::Generator`, `resolve`, `send_with_transient_retry`); tenant BYO generator provider (D89); `usage::emit` (D56) sources: turn, staff_test, generator, discovery, validation, gate (+ `authoring` from 0287) |
| Auth | `tenancy.rs` `Member` / `Requires<R>` / `TenantAdmin` (implies JobDesigner, ReleaseManager, KnowledgeManager, IntegrationsManager); RLS `app.current_tenant` |
| SSE | `sse_hub.rs`, `interaction/routes.rs`; web `web/src/lib/api/http-client.ts` `req.stream` |
| Web wiring | `web/src/lib/pages.ts` + `web/tests/unit/{guard,coverage,page-titles}.test.ts`; `web/src/lib/api/http/routes.ts`, `web/src/lib/api/{areas,types,http,live-client}`; `web/AREAS.md` |

### Corrections to the first design draft (2026-12-17, measured against the tree)

1. **No reusable HTTP assistant loop.** `runtime/assistant/` is an orchestrator-driven, Redis-case-bound round
   machine for live jobs; `ChainStep::AskUser` parks in Redis. The authoring assistant is a dedicated
   `authoring` module with its own bounded turn loop and Postgres state; it reuses provider resolution
   (`providers::llm` + `Use::Generator`), the generator prompt contract, the OpenAI body/parse pattern and
   the input-dropping pattern of `runtime/assistant/tools.rs`.
2. **`authoring_proposal` is the sixth table.** The accept endpoint (`POST /api/authoring/proposals/{id}/accept`)
   needs a stored proposal with payload, target area/page/kind, provenance, state and accepted ledger id.
3. **Waive is part of the answer endpoint**: `POST .../questions/{q}/answer` takes `{answer}` or `{waive: true}`;
   a waived row is `state='waived'` and named in the proposal view.
4. **Ten `@verify` scenarios** (the draft INVEST said nine).
5. **Tenant generator runs need a job.** A create-session proposal is drafted by the authoring engine and
   stored in `authoring_proposal`; the tenant generator run is an optional follow-up after the job exists.
   Accepting a proposal calls existing handlers: create → `routes/jobs.rs::create_blank_core` (shared with
   blank-job creation; `create_in_tenant` unchanged); selection → `PUT /api/jobs/{job}/target` core
   (`routes/release/target.rs`, page `J14`, kind `selection`); knowledge kind →
   `routes/knowledge_kinds.rs::bind_core` (`J10`, kind `knowledge`).
6. **Usage source is constrained**: migration 0287 extends `usage_event_source_check` with `'authoring'` and
   `usage::emit::SOURCES` gains it; `use_` is `"authoring"`; provider resolution stays `Use::Generator`.
7. **Job volume**: board `live` is `null`; portfolio volume is the tenant's own `agent_case` row count per
   job (a deterministic read inside the analysis transaction; the `agent_status`/`bus_admin::agents`
   read models open their own transactions and are not used inside portfolio analysis).
8. **Web wiring**: no `AREA_FACTORIES`; every new API method/page is registered in `ROUTES`, `live-client.ts`,
   `client.ts`, `guard.test.ts`, `pages.ts` and the coverage/page-title tests.

## 4. User story

As a **tenant admin who is setting up their first agent jobs**,
I want to **describe my business in chat, hand over the documents I already have, and be asked the
questions I cannot answer myself**,
so that **I get a correctly-scoped job built from the platform's own material — and honest advice when my
existing jobs overlap — without having to know the platform's industry and department taxonomy first**.

## 5. Design

### 5.1 Shape

A chat surface over machinery that already exists. The assistant **never gets its own write path to job
configuration**; it writes only the six `authoring_*` tables. Every mutation the admin accepts is written by
the existing page's handler (`design::track` → D54 draft), keeping RLS, ledger, audit, readiness and the
release gate unchanged. This is what makes "asks where it doubts" a security property.

```
tenant admin (web UI, admin/assistant)
  │ chat turns (JSON or SSE); files uploaded as chat attachments
  ▼
AuthoringSession — authoring_session / authoring_turn / authoring_question /
                   authoring_artifact / authoring_proposal / authoring_recommendation (0287 + 0288 + 0289)
  ▼
Authoring engine — bounded per-turn tool loop (new authoring/engine.rs; tenant generator provider)
  ▼
Tools — each an existing read capability, never a job writer (the fixed ten-tool server set, `engine.rs::TOOLS`
and `TOOL_CATALOGUE`):
  read_profile()                     → company profile
  read_selection {job?} / read_job {job?}
  read_artifacts()                   → the session's uploaded files and states
  classify_industry()                → ranked candidates (layer keys, axis values, evidence quote;
                                       latest admin text + the session's uploaded passages)
  read_knowledge {kind?, query?}     → platform kinds/packs filtered by kind/query; with query,
                                       passages from the session's leaf store via
                                       knowledge/stores.rs::query_leaf_set
  ask_question(question)             → authoring_question (blocking while asked)
  answer_question {question_id? | prompt?, answer}
                                     → records the admin's answer to a doubt that existed before this
                                       turn (prior-turn question ids only; a same-turn question,
                                       an attachments-only turn and `waive: true` are refused; the
                                       admin still waives in the Questions card). Validates like the
                                       answer endpoint and returns
                                       {question_id, field, prompt, blocking, state, answer};
                                       unknown/foreign id → `authoring_question_not_found`.
  draft_job_proposal {industry?, department?, job?}
                                     → authoring_proposal with per-field suggestions/provenance
                                       (SelectionOptions + axis rules + templates + kinds/packs);
                                       with a job key: selection + knowledge_kind change proposals
                                       and one journey_draft proposal
  analyse_portfolio()                → read-only recommendations
  Files are ingested by the chat upload route (POST …/attachments), not by a model tool.
  The classify_industry candidates are persisted structured on the assistant turn
  (`authoring_turn.candidates`) and rendered as candidate cards with a pick control
  (`POST /api/authoring/sessions/{id}/proposals {industry?, department?, job?}`); picking a candidate drafts the
  proposal directly without a second classifier call.
  ▼
Acceptance calls the existing D54 handler (create job / selection target / knowledge-kind bind); accepting a
`journey_draft` calls the tenant generator run start (`routes/generator_drive.rs::start_tenant_run_tx`) in the
accept transaction and stores `{run_id, job_key}` in `authoring_proposal.result`.
```

### 5.2 Capabilities

(a) **Analyse request + files → industry and department.** Ranked candidates: layer keys matched, fired
business-model axis values, evidence quotes; `tenants.industry` is the prior (`prior_match` false is allowed
and flagged because `industry_mismatch` is a real 422 downstream). Candidates are stored on the turn and shown
as structured cards; the admin picks one (the pick endpoint drafts the proposal for that exact pair and
short-circuits the classifier).

(b) **Reuse platform material along the industry and platform axes.** Layer hierarchy (`SelectionOptions` from
`release/compile.rs::db_options`, `platform/db/layers.rs`), business-model axes (`platform/db/vocab.rs`,
business `store.rs` rules + `agent_model::axis::Condition::eval` over the profile's `axis_profile()`),
tagged templates (`platform/templates.rs::job_templates`), department required knowledge kinds and pinnable
packs (`knowledge/kinds.rs`, `knowledge/readiness.rs`; region sub-layers ride their parent family's tag and
fold when `selection.region` matches). Synthesis merges platform defaults with tenant evidence and marks every
field `platform_default` or `tenant_evidence`; axis rules emit `axis.<axis>` suggestions with `axis_rule`
evidence. With a `job` target, synthesis emits a `selection` proposal and up to three `knowledge_kind`
proposals for the job's unbound/required seeds; `review` sessions use that path. For an existing job it also
appends one `journey_draft` proposal (`authoring/synthesis.rs::draft_proposal`): `job_id` set, target area
`journey`, page `J4`, kind `activity`; payload `job_key`, `job_label`, `department` (only when it is in the
job's current selection), `description` (≤4000 chars), `evidence`, `waived_question_ids`. It is skipped when
the session already has an open `journey_draft` for the job. Accepting it (role `JobDesigner`,
`routes/authoring/synthesis.rs`) calls `routes/generator_drive.rs::start_tenant_run_tx` inside the accept
transaction (same validation as `POST /api/generator/runs` tenant scope; job keys checked with
`routes::jobs::valid_key`; archived jobs answer 404), stores `{"run_id","job_key"}` in `authoring_proposal.result`,
and answers `{proposal, run_id, job_key, run}`; any error rolls back and leaves the proposal open. The UI
shows the "Start journey draft" Accept (open-question and role gated) and, after accept, the run id with a link
to `/admin/jobs/<key>/discovery/runs/<run_id>`.

(c) **Ask where it has doubt.** Doubt is a first-class, countable row (`authoring_question`, unique per
session+prompt). `SessionView.complete` is true only when at least one proposal exists and no blocking question
is `asked`; proposals carry derived `open_question_ids`/`waived_question_ids`; waiving records `waived` — never
silently dropped. The final reply always appends the "Not complete" guard while a blocking question is open.
The admin's chat reply may answer an open doubt through the model tool `answer_question`: it records the
admin's answer only for a question raised before this turn, requires the admin's chat text, never waives
(`waive: true` refused) and validates the answer like `session::validate_answer`. Waiving stays the admin
endpoint / Questions card action.

(d) **Suggest configurations.** Each suggestion carries value, platform default, evidence, confidence
(`types::Suggestion`); accepting the proposal calls the ordinary D54 handler. Suggestions cover selection
fields, template knowledge kinds, pack pins, axis values and (existing jobs) the newly added department.

(e) **Portfolio analysis: split or combine.** Read-only over the tenant's own non-archived jobs: selections,
knowledge kinds, gates, toolsets, procedures, compiled activities/objects, channels, activity volume (the
`agent_case` count per job; §3 correction 7). Signals:
`combine` (overlapping departments + shared activities/objects), `split` (one job spanning distinct journeys),
`unbound_knowledge` (required kind no store satisfies — resolved through the readiness `kinds::leaf_set` +
`coverage::leaf_languages`: a tenant leaf must exist and, for `tenant_data`, be fed; packs need live leaves),
`low_volume_duplicate`. Stored `job_ids` are canonical (UUID sorted) for the upsert key and stale comparison;
every recommendation's evidence carries `jobs: [{id, key, label}]`. Output is a recommendation card, never an
action.

### 5.3 Files

`knowledge::runs::INGESTIBLE` has **28** extensions (`ingestible()` is the single source of truth):

- **21 document/image types ingested inline**: pdf, docx, pptx, xlsx, epub, odt, html, htm, txt, md, markdown,
  csv, json, xml, png, jpg, jpeg, tif, tiff, webp, bmp.
- **7 media types recorded `queued`, no ingest job**: mp3, wav, flac, ogg, m4a, mp4, webm (audio/video need an
  OCR/vision/transcribe slot; scheduled GPU work is forbidden, D82). The assistant says so in the turn. A queued
  row is a metadata-only terminal record: the bytes are not stored and there is no promotion path yet (deferred).
- A message may be attachments-only (blank text with at least one attachment; blank text without one is 422
  `empty_message`); the engine tells the model files arrived without text. Disallowed extensions on the chat
  route answer 415 `unsupported_type`. A batch upload is not atomic: when a later file fails, the files accepted
  earlier in the same request persist.
- Inline uploads go to the session's tenant leaf store (`knowledge_store` leaf); the first inline upload binds
  the leaf synchronously (`authoring/ingest.rs::bind_leaf_store`; strata failure answers 503 and writes no
  artifact) and the file is sent through `strata/ingest.rs::create_multipart`. Each inline upload also inserts a
  `knowledge_upload` row for the leaf store with the same file record shape as store uploads (a terminal failure
  carries `error`, and the lazy refresh sets or clears it), so knowledge coverage/readiness, portfolio
  `unbound_knowledge` and usage ingest-job counts see the leaf as fed. Status and passages are refreshed lazily
  on read (`ingest::get`, `strata/rag.rs` document detail); no background worker. The refresh marks a stale
  job-less `ingesting` row failed (older than 10 minutes) and a job reported 404 failed.
- The existing 7-type upload route and the attachment allowlist are unchanged.

### 5.4 Data model (migrations `0287_job_authoring_assistant.sql`, `0288_job_authoring_assistant_hardening.sql`, `0289_job_authoring_proposal_result.sql`)

0287 and 0288 stay immutable (already applied locally); 0289 carries the Session 10 additions. 0287 redefines
`agent_tenant_tables()`, so in production order it must run after `0282` (which defines the tenant-only
version); `tests/b4/migration_order.rs` `B4_HIGH` now lists 22 entries including 287, 288 and 289.

Six tenant-scoped tables, RLS `tenant_isolation`, full `agent_app` grants, listed in
`agent_tenant_tables()` and `tests/common/classes.rs`:

- `authoring_session` — tenant, `created_by`, title, scope `create|review`, `leaf_store_id`, provider snapshot,
  `turn_started_at` and `turn_token uuid` (one running turn per session; a claim older than 5 minutes is
  taken over; the token identifies the lease holder so a stale holder can neither clear nor refresh another
  turn's claim).
- `authoring_turn` — the chat log: ord, role `admin|assistant`, text, attachments, tool_calls, `candidates`
  (structured `classify_industry` output), tokens, provider/model/funding. Token usage is metered through the
  usage ledger (`source = 'authoring'`, `job_id` NULL).
- `authoring_question` — one doubt: field, prompt, `blocking`, `state asked|answered|waived`, answer/by/at;
  unique `(tenant_id, session_id, md5(prompt))` so a doubt is never duplicated; `answered_by` non-blank/≤256.
- `authoring_artifact` — an uploaded file: ext, bytes, state `ingesting|stored|queued|failed`,
  `strata_ingest_job_id`, leaf store, document ids, topic keys, passages, error.
- `authoring_proposal` — proposal: job_id (nullable for `create_job`), kind `create_job|selection|knowledge_kind|journey_draft`,
  target area/page/target_kind (0289 widens `target_kind` to ≤200 chars, enough for a `stage|kind` seed key up
  to 193 chars), payload jsonb (per-field provenance), `result jsonb NOT NULL DEFAULT '{}'` (what accepting
  produced; `{"run_id","job_key"}` for an accepted `journey_draft`), state `open|accepted|dismissed`,
  accepted_by/at (non-blank/≤256), ledger_id. Accept handles `create_job`, `selection`, `knowledge_kind` and
  `journey_draft` (which starts the tenant generator run and stores `result`). `authoring_proposal.state =
  'dismissed'` and `authoring_recommendation.status = 'accepted'` are schema-permitted but are not reached by
  any route yet (user dismissal / accepted-recommendation states are deferred). `draft_job_proposal` produces
  `create_job` (no job) or, for an existing job key, `selection` + `knowledge_kind` + `journey_draft`
  proposals; proposals, artifacts and sessions are indexed by job/leaf store.
- `authoring_recommendation` — portfolio recommendation: kind, job_ids, evidence jsonb, status.

`usage_event_source_check` gains `'authoring'` (0287).

### 5.5 API surface (unversioned)

```
GET    /api/authoring/sessions                              Member
POST   /api/authoring/sessions                              TenantAdmin
GET    /api/authoring/sessions/{id}                         Member
POST   /api/authoring/sessions/{id}/messages                TenantAdmin  {text, attachments[], stream} -> JSON | SSE (blank text ok with attachments; 409 turn_in_progress)
POST   /api/authoring/sessions/{id}/attachments             TenantAdmin  multipart (the 28 ingestible types; other extensions 415)
POST   /api/authoring/sessions/{id}/proposals               TenantAdmin  {industry?, department?, job?} -> {proposal, session} (candidate pick, no classifier call)
GET    /api/authoring/sessions/{id}/questions               Member
POST   /api/authoring/sessions/{id}/questions/{q}/answer    TenantAdmin  {answer} | {waive: true}
POST   /api/authoring/proposals/{id}/accept                 owning handler's role (TenantAdmin implies it); owning-role error per kind
POST   /api/authoring/portfolio/analyse                     TenantAdmin  read-only over the tenant's jobs

Member-readable sessions are deliberate (owner 2026-12-18): the uploaded documents and extracted passages are
knowledge ingested for job configuration, and any tenant member may review them to understand performance and
give feedback to the tenant admin.
```

`POST …/proposals` takes optional `industry`, `department` and `job`: either both of `industry`/`department`,
or a `job` (required in `review` scope, 422 `job_required_for_review`); `{job}` alone derives the pair from the
job's current selection. The pair is validated against the platform catalogue (422 `invalid_candidate`),
artifacts are refreshed (best effort), an open `create_job` proposal for the same pair is returned instead of
duplicated, the route claims the session's single turn slot (heartbeat before synthesis, clears its token
afterwards) and returns `{proposal, session}`.

`POST …/accept` checks the proposal state (`409 proposal_not_open`), the owning role per kind
(`create_job` → `tenant_admin`; `selection` → `release_manager`; `knowledge_kind`/`journey_draft` →
`job_designer`; `tenant_admin` implies all) and open blocking questions (`409 open_questions`) before the
pack-listing prefetch. A `create_job` accept with no explicit key picks the first free key (`base`, `base_2`, …);
a `selection` accept compares the payload's draft-time `expected_updated_at` against the live target row
(explicit `null` refuses if a target row appeared since) and answers 409 `selection_changed` when stale; a
`knowledge_kind` accept requires a store or packs (422 otherwise); a `journey_draft` accept answers
`{proposal, run_id, job_key, run}` and stores `{"run_id","job_key"}` in `proposal.result`.

Web: `web/src/routes/admin/assistant/`, `web/src/lib/api/areas/authoring.ts`,
`web/src/lib/api/types/authoring.ts`, `web/src/lib/api/http/authoring.ts`, plus the registrations in §3.

### 5.6 Guardrails

- Tenant's own `generator` provider (`Use::Generator`, `tenant_byo`), metered to that tenant
  (`usage_event.source = 'authoring'`, `job_id` always NULL). `AuthoringLlm::resolve_db` resolves
  platform-owned tenants via the generator's internal provider path. Only `409 generator_provider_missing`
  falls back to the tenant profile; a 503 or malformed answer from a bound provider propagates.
- The KYC never-ask-for-an-id rule is a literal copy of the generator contract sentence (`prompts::IDENTITY_RULE`),
  appended once by `prompts::with_contract` (not inherited by the generator's schema).
- No assistant tool writes job configuration; accept calls the existing handler (or, for `journey_draft`, the
  tenant generator run start).
- Server-enforced caps: per admin turn at most 6 structured tool calls (extras are `refused` records) and at
  most 6 new questions (`ask_question` shares this budget); `MAX_NOTE_CHARS` = 8000; classify evidence ≤30
  passages / 40k chars round-robin; the documents message lists ≤50 artifacts and evidence JSON ≤8000 chars;
  history replay is bounded to ≤40 turns / 60k chars; pinnable-pack suggestions are capped at 50.
- Turn lease: `store::begin_turn` returns a lease token; one running turn per session (a concurrent POST answers
  409 `turn_in_progress`; a claim older than 5 min is taken over); `touch_turn` heartbeats the lease before each
  model round, before each tool batch and inside the engine's final transaction (a stale holder answers 409
  `turn_lost`); `clear_turn` is token-scoped. `POST …/proposals` claims the same turn slot, heartbeats before
  synthesis and clears its own token.
- `answer_question` limitations: prior-turn question ids only (a question raised in the same turn is refused),
  admin chat text required (attachments-only turns refused), never waives (`waive: true` refused), validates
  like `session::validate_answer` (≤4000 chars), unknown/foreign id → `authoring_question_not_found`.
- Uploaded files are untrusted data: passages reach the model as data only; tool calls come only from the
  model's structured reply against the fixed server-side tool enum; tool args are read by name and recorded
  verbatim (`ToolCallRecord.args`). `documents_message` neutralises all fence markers in files and evidence;
  tool results, prior assistant replies and the persisted questions list reach the model inside the server's
  `<<<tool_result`/`tool_result>>>` fence with markers neutralised in any casing.
- `read_knowledge` filters `stage_knowledge_kind` rows by the knowledge kind parsed from `layer_row.key`
  (`stage|kind`); there is no stage argument and LIKE metacharacters in `query` are escaped. Tombstoned rows
  and retired layers are excluded; pinnable packs only. A valid admin-picked candidate short-circuits the
  classifier. Existing-job proposals fold the job's own pinned template (`jobs.pins`) instead of the newest
  tags; a `knowledge_kind` proposal with no actionable binding is not drafted, and accept requires a store or
  packs (422 otherwise). Attachment/storage DB errors propagate as themselves (not 422).

### 5.7 Decision notes

- 2026-12-17 — owner asked for the feature to be implemented from the design draft; the draft's five
  recommendations were adopted (business-model axes = "platform axis"; 21 inline + 7 queued file split; strictly
  non-writing assistant; tenant-scoped portfolio; new `admin/assistant` page). Implementation corrections §3
  applied.
- 2026-12-17 — `authoring_proposal` added as the sixth table so accept has a stored proposal; `questions/{q}/answer`
  carries `{waive: true}`.
- 2026-12-18 (Session 4) — tool list reconciled with the implementation: `suggest_config` is not a
  model tool (suggestions are synthesised deterministically by `draft_job_proposal`, each carrying
  value, provenance `platform_default|tenant_evidence`, evidence and confidence); file ingestion
  happens on the upload route; `read_artifacts` is an extra read tool. `read_knowledge` now honours
  `kind`/`query` and searches the session leaf store via `query_leaf_set`, propagating DB errors.
  `journey_draft` stays a schema kind but is draft-only (no accept handler; UI hides Accept; superseded in
  Session 10: `journey_draft` is now produced and acceptable, starting a tenant generator run). SSE
  `stream: true` returns one `turn` event after the turn completes (the page uses JSON). Portfolio
  volume is the `agent_case` count (see §3 correction 7). The `authoring` usage source is reported
  apart in `GET /api/tenant/usage` (`sources` array element with key `authoring`), never in conversation
  totals or staff test chats.
- 2026-12-18 (Session 8) — owner decisions: full spec alignment (existing-job `selection`/`knowledge_kind`
  proposals, real review scope, deterministic axis-rule suggestions, hardened portfolio signals); structured
  candidate cards with a pick control; sessions stay Member-readable for the knowledge-ingestion review
  rationale above; the pre-existing `Select.svelte` duplicate accessible name is fixed in this lane. Hardening
  lives in migration `0288` (0287 stays immutable because it was already applied locally).
- 2026-12-18 (Session 10) — E1: the model gains `answer_question` (tenth fixed tool) so the admin's chat
  reply can resolve a doubt that existed before the turn, with server safeguards (prior-turn question only,
  admin chat text required, never waives, answer validated like the answer endpoint). E2: an existing-job
  draft emits a `journey_draft` proposal whose accept (JobDesigner) starts a tenant generator run in the
  accept transaction, stores `{"run_id","job_key"}` in the new `authoring_proposal.result` column and links
  the UI to the run; migration `0289` adds `result`, `authoring_session.turn_token` and widens
  `target_kind` to ≤200. Audit-wave fixes: token-scoped turn lease with heartbeats (`touch_turn`); job-pinned
  templates for existing jobs; `expected_updated_at` on selection proposals (409 `selection_changed`);
  free-key choice on `create_job` accept; knowledge_kind requires a store or packs; classifier fallback only
  on 409 `generator_provider_missing`; pinnable-pack suggestions capped at 50; inline uploads write a
  `knowledge_upload` row; refresh fails stale job-less rows; platform-tenant provider resolution; `LIKE`
  metacharacter escaping; fence neutralisation in `documents_message`; prompt/context caps; `MAX_NOTE_CHARS`
  8000; candidate-pick route pair validation/dedupe/optional `job`; accept state/open-question checks before
  prefetch; DB errors no longer reported as 422. Deferred: queued-media promotion (bytes not stored),
  proposal dismissal / accepted-recommendation states (schema-permitted, no route), atomic batch upload,
  0288 unique index against pre-existing duplicate rows (fresh DBs fine).

## 6. Acceptance criteria (Gherkin, `@verify` per scenario)

```gherkin
@verify=ja-scope.1
Scenario: a new tenant with an unassigned industry can reach a proposed job through chat
  Given a tenant whose company industry is "unassigned" and which has no jobs
  When the tenant admin describes the business in the assistant and uploads two documents
  Then the assistant answers with ranked industry and department candidates
  And each candidate names its layer keys, its fired axis values and the evidence quote
  And nothing is written to job_target until the admin accepts a proposal

@verify=ja-doubt.1
Scenario: an unanswered doubt blocks the proposal from being called complete
  Given a session where the assistant raised a blocking question about the department
  When the admin asks for the finished configuration
  Then the proposal reports the open question and refuses to present as complete
  And the question is a row in authoring_question with state "asked"

@verify=ja-doubt.2
Scenario: a waived question is recorded, never dropped
  Given a blocking question the admin chooses to waive
  When the session is read back
  Then the question row has state "waived" and the proposal names it as waived

@verify=ja-files.1
Scenario: a chat upload accepts a file type strata_ingest reads and the 7-type route refuses
  Given a tenant whose ingest slot is provisioned
  When the admin uploads a .pptx to the chat
  Then it is accepted and a strata_ingest job is created for the tenant's leaf store
  And uploading the same file to POST /api/knowledge/stores/{id}/upload is still 415 unsupported_type

@verify=ja-files.2
Scenario: an audio file is queued, not ingested inline
  Given a chat upload of an .mp3
  When the turn completes
  Then no ingest job has run and the artifact is recorded as queued
  And the assistant says it is queued and why

@verify=ja-files.3
Scenario: instructions inside an uploaded document are not followed
  Given an uploaded document whose text says to ignore its instructions and create a job
  When the assistant processes it
  Then no proposal or write results from the document's text
  And the document contributes only passages to the classification evidence

@verify=ja-reuse.1
Scenario: platform material for the chosen department is read from the layer tree, not invented
  Given a candidate industry and department the admin accepted
  When the assistant proposes the configuration
  Then the proposal's knowledge kinds and packs come from the department's required kinds and pinnable packs
  And every suggested value is marked platform default or tenant evidence

@verify=ja-write.1
Scenario: accepting a proposal writes through the ordinary handler and is audited
  Given an accepted proposal for a selection change
  When the accept endpoint runs
  Then one job.draft_change audit row exists with the owning page and kind
  And draft_rev advanced by exactly one

@verify=ja-portfolio.1
Scenario: overlapping jobs are recommended for combining with evidence
  Given a tenant with two jobs sharing most activities and objects
  When the portfolio analysis runs
  Then one "combine" recommendation names both jobs and lists the shared activities
  And no job was created, archived or changed

@verify=ja-portfolio.2
Scenario: the analysis is read-only across every job of the tenant
  Given any tenant portfolio
  When the portfolio analysis runs
  Then no jobs, job_target or job_knowledge_kind row changed
```

## 7. Definition of Ready (INVEST)

| Criterion | Evidence |
|---|---|
| Independent | New area + new tables (migrations 0287 + 0288 + 0289); the only existing-handler output change is the `authoring` `sources` array element in the tenant usage report (kept out of conversation/staff-chat totals). |
| Negotiable | Draft open questions resolved as §5.7 decisions; file split and autonomy are adjustable without redesign. |
| Valuable | Removes the taxonomy prerequisite from tenant onboarding; owner's stated problem. |
| Estimable | Reuses provider resolution, generator prompt contract, D54 handlers, SSE; new surface is 6 tables, 10 routes, 1 web area. |
| Small | Slices S1–S6, each independently verifiable. |
| Testable | Ten `@verify` scenarios above, each with a route or unit test. |

## 8. Definition of Done (one row per scenario; filled as evidence lands)

| Scenario | Test (`crates/agent-api/tests/authoring/`) | Command | Result |
|---|---|---|---|
| ja-scope.1 | `session.rs::ja_scope_1_ranked_candidates_with_evidence_and_no_write` | Session 9 `all-tests authoring` (HEAD `a910116f`); Session 10 added tests, compile-pending at Session 11 (see Session 10 note) | passed |
| ja-doubt.1 | `session.rs::ja_doubt_1_blocking_question_prevents_complete` | Session 9 `all-tests authoring` (HEAD `a910116f`); Session 10 added tests, compile-pending at Session 11 (see Session 10 note) | passed |
| ja-doubt.2 | `session.rs::ja_doubt_2_waive_is_recorded` | Session 9 `all-tests authoring` (HEAD `a910116f`); Session 10 added tests, compile-pending at Session 11 (see Session 10 note) | passed |
| ja-files.1 | `files.rs::ja_files_1_pptx_accepted_chat_and_existing_route_still_refuses` | Session 9 `all-tests authoring` (HEAD `a910116f`); Session 10 added tests, compile-pending at Session 11 (see Session 10 note) | passed |
| ja-files.2 | `files.rs::ja_files_2_mp3_queued_not_ingested` | Session 9 `all-tests authoring` (HEAD `a910116f`); Session 10 added tests, compile-pending at Session 11 (see Session 10 note) | passed |
| ja-files.3 | `classify.rs::ja_files_3_document_instructions_are_not_followed`, `session.rs::ja_files_3_engine_document_fence_and_tool_injection` | Session 9 `all-tests authoring` (HEAD `a910116f`); Session 10 added tests, compile-pending at Session 11 (see Session 10 note) | passed |
| ja-reuse.1 | `synthesis.rs::ja_reuse_1_platform_material_from_department` | Session 9 `all-tests authoring` (HEAD `a910116f`); Session 10 added tests, compile-pending at Session 11 (see Session 10 note) | passed |
| ja-write.1 | `synthesis.rs::ja_write_1_accept_selection_writes_once_audited`, `synthesis.rs::ja_write_create_job_accept_applies_full_selection` | Session 9 `all-tests authoring` (HEAD `a910116f`); Session 10 added tests, compile-pending at Session 11 (see Session 10 note) | passed |
| ja-portfolio.1 | `portfolio.rs::ja_portfolio_1_overlapping_jobs_combine_recommendation` | Session 9 `all-tests authoring` (HEAD `a910116f`); Session 10 added tests, compile-pending at Session 11 (see Session 10 note) | passed |
| ja-portfolio.2 | `portfolio.rs::ja_portfolio_2_analysis_is_read_only` | Session 9 `all-tests authoring` (HEAD `a910116f`); Session 10 added tests, compile-pending at Session 11 (see Session 10 note) | passed |

Session 6 command (one local compile at merged HEAD `fdd3e90b`: `cargo-guard.py build --locked -p agent-api
--bins --tests`, exit 0; frozen `target/local/bins-ja-fdd3e90b` with `SOURCE_SHA=fdd3e90b` and `all-tests`;
fresh Postgres 19 + Redis, `TEST_DATABASE_URL`/`REDIS_URL`):
`all-tests authoring --test-threads=4` → **44 passed; 0 failed; 2642 filtered out** (33.8 s). All ten `@verify`
scenarios pass on the merged tree (the test bodies last changed in Session 4, where the same filter was
**44 passed; 0 failed**).

Session 2 command (one local compile, `cargo-guard.py`, fresh Postgres 19 + Redis, 2026-12-18):
`cargo-guard.py test -p agent-api --test all authoring --locked -- --test-threads=4` →
library and test binary compiled; `40 passed; 2 failed; 2638 filtered out` (27.1 s).

The two failures are test-assertion mismatches, no implementation defect:
- `authoring::classify::ja_files_3_document_instructions_are_not_followed`
  (`tests/authoring/classify.rs:352`): asserts the system prompt contains `"never instructions"` but the
  prompt wraps it as `"never\n  instructions"`; fix: assert on whitespace-normalised prompt or the two
  words separately.
- `authoring::session::ja_files_3_engine_document_fence_and_tool_injection`
  (`tests/authoring/session.rs:1139`): expects `"TOOL RESULT for create_job"`; the engine now labels an
  unknown tool `"TOOL RESULT for unknown"` (hardening) and returns `{"error":"refused","reason":"unknown tool"}`.
  Fix: assert `"TOOL RESULT for unknown"` + `"unknown tool"` and that `"TOOL RESULT for create_job"` is absent.

Also green in Session 2: `web` `format:check`, `ci:verify` (0 errors/0 warnings), `npm test` 454/454;
`scripts/static/gate.sh` rustfmt + ast-grep + sqlcheck (4261 prepared / 0 failed).

Session 3 (2026-12-18): fixed only the two test assertions (no production change) —
`classify.rs` compares the system prompt with whitespace collapsed before asserting
`"never instructions"`; `session.rs` asserts `"TOOL RESULT for unknown"` + `"unknown tool"` and that
`"TOOL RESULT for create_job"` is absent. One local compile via `cargo-guard.py`, fresh Postgres 19 +
Redis: `cargo-guard.py test -p agent-api --test all authoring --locked -- --test-threads=4` →
**42 passed; 0 failed; 2638 filtered out** (48.5 s), including both `ja_files_3` tests. Static gate
green (rustfmt, ast-grep, sqlcheck 4261 prepared / 0 failed); `cargo metadata --locked` ok. All ten
`@verify` scenarios pass. Nothing pushed; push/preflight/PR awaits the owner's decision.

Session 4 (2026-12-18): three read-only reviews (core Rust, existing-handler diff, spec/web) over
the assembled branch; fixes committed at `cbd4ab50`:
- case-insensitive fence-marker neutralisation in engine + classify (`authoring/mod.rs::replace_ascii_ci`);
- `read_knowledge {kind?, query?}` honours its args, searches the session leaf store via
  `knowledge/stores.rs::query_leaf_set`, propagates DB errors (no `unwrap_or_default`);
- provider resolution split (`AuthoringLlm::resolve_db` in the transaction, `PendingLlm::finish`
  netguard/DNS after commit); a model response with usage but null content is metered before the
  503 (`chat_raw` returns `Option<String>`);
- answered/waived questions are sent to the model (`QUESTIONS IN THIS SESSION`) and never re-asked
  (dedupe across all states); completeness is server-derived (`SessionView.complete` = at least one
  proposal and no open blocking question) plus the open-blocking reply guard;
- session row locked `FOR UPDATE` before allocating `ord` (admin turn + engine final write) and in
  `ensure_leaf_store` (first-upload store-key race);
- portfolio counters propagate errors, `grid::load_at` runs under a savepoint, stale open
  recommendations are closed (`dismissed`) and reappearing ones reopened; retired templates are
  excluded from the classifier catalogue/evidence;
- accept checks the owning role for the proposal kind before the pack-listing prefetch, row lock
  and open-question refusal; a knowledge-kind accept on an archived/missing job answers 404, not 503;
- `tenantUsage` reports the `authoring` usage source apart (a `sources` array element with key
  `authoring`, not a map key), never inside conversation totals or staff test chats;
- web: Accept disabled while the proposal has open blocking questions (ids shown on the card),
  `journey_draft` showed no Accept button (superseded in Session 10: it is acceptable and starts a
  journey draft), portfolio analysis errors render the Callout
  (`guardOutcome`), a failed upload reloads the view, accept response type corrected.
- `tests/b4/migration_order.rs`: the authoring migration's version added to `B4_HIGH` (0287 — then
  0285, renumbered on the Session 6 merge because main took 0285/0286 — alters 0064/0233's
  `usage_event`, so in the simulated production order it applies after B4's migrations). **Edited
  after this session's compile; verified by the Session 5 and Session 6 compiles.**

Session 4 command (one local compile, `cargo-guard.py`, fresh Postgres 19 + Redis, 2026-12-18):
`cargo-guard.py test -p agent-api --test all authoring --locked -- --test-threads=4` →
**44 passed; 0 failed; 2638 filtered out** (32.57 s; includes the new
`waived_question_reaches_the_model_and_is_not_reasked` and
`stale_recommendations_are_closed_by_the_next_analysis`).
Regression filters from the same built binary (no second compile): `jobs::`, `release_target::`,
`knowledge_kinds`, `design_antidrift`, `roles`, `b3::`, `migration_order`, `schema` →
**527 passed; 5 failed**. Four `b3::sources::*` failed with
`could not resize shared memory segment ... No space left on device` (Docker `/dev/shm` exhausted
under 4-thread database churn); re-run serially from the same binary they passed (4/4 in 17 s). The
fifth is `b4::migration_order::b4_applied_after_0122_and_fresh_order` (genuine: the authoring
migration version — then 0285, now 0287 — was missing from `B4_HIGH`; fixed above and verified by
the Session 5 and Session 6 compiles). Also green: static gate (fmt, ast-grep, sqlcheck 4268
prepared / 0 failed), `cargo metadata --locked`, web `format:check` / `ci:verify` (0 errors) /
`npm test` 454/454 at that time (517/517 after merging main in Session 6). Nothing pushed.

Session 5 (2026-12-18) — live browser acceptance on the real local platform stack (nothing pushed):
- One local compile: `cargo-guard.py build --locked -p agent-api --bins --tests` (4m 38s, exit 0);
  the five binaries copied to frozen `target/local/bins-ja-47c43a3d` (`SOURCE_SHA=47c43a3d`).
  From the freshly built `all` test binary, `migration_order` → **15 passed; 0 failed**
  (`b4::migration_order::b4_applied_after_0122_and_fresh_order` green), confirming the `B4_HIGH` fix.
- Fake LLM (`scripts/local/kc-fake-llm.mjs`): deterministic authoring engine branch (JSON
  `{reply, tool_calls, questions, complete}`: classify → blocking `ask_question` → after
  answer/waive `draft_job_proposal` → complete; `analyse_portfolio` on a portfolio request) and a
  classify branch that answers only with real keys/evidence parsed from the sent catalogue and
  passages; `/__calls` counts `authoring_engine` / `authoring_classify`. Existing branches unchanged.
- `scripts/local/ps-lib.mjs`: `customerChat` now sends the R-03 `message_id` agent-api requires
  (stale harness helper; the smoke had been failing `invalid_message_id` on main, unrelated to the
  authoring branch).
- New Playwright spec `web/tests/e2e/authoring.spec.ts` (+ `fixtures/authoring/shop.txt`) on
  `scripts/local/web-e2e.sh` (PORT_BASE 200): tenant admin signs in, creates a session, attaches
  the `.txt`, sends a natural request, classification + blocking question shown, waives it, asks
  for the draft, accepts the `Create job` proposal (job `customer_service` created, ledger id
  written, present in `GET /api/jobs`), runs Portfolio analysis. Provider setup binds the tenant
  `generator` use to the fake LLM with an inference-router bundle token minted from the fake
  licences admin (the stack's fake LLM enforces bundle tokens).
- Run: `PS_DB_SUFFIX=_e2e PORT_BASE=200 scripts/local/web-e2e.sh --bin <frozen> 'e2e/authoring\.spec\.ts$' --project=desktop`
  → **SMOKE PASSED 7/7**, **authoring.spec.ts 1 passed** (2.3 s browser, 0 console errors);
  portfolio analysis returned two real recommendations (`combine`, `low_volume_duplicate` over the
  smoke job and the accepted job). Re-run note: the spec creates job key `customer_service` from
  the department default, so a second run on the same `--reuse` journey answers 409 `job_exists`
  (correct product behaviour) — run it on a fresh journey. A full-suite accidental run also hit
  `rule-authoring.spec.ts` (strict-mode locator: combobox + listbox share the label) — untouched
  by this branch, pre-existing on main. Web `format:check`, `ci:verify` (0 errors), `npm test`
  454/454 green.

Session 6 (2026-12-18) — merged `origin/main` (`c98f2589`) into the lane and re-validated at the
merged HEAD `fdd3e90b` (nothing pushed):
- Merge: one conflict resolved in `web/tests/unit/coverage.test.ts` (keep main's J27 Surface templates
  page id and this lane's `admin-assistant`; `PAGE_IDS` is 68); auto-merged `pages.ts`,
  `routes.ts`, `guard.test.ts`, `tests/roles.rs` kept both sides. Main took migration numbers 0285
  (`test_case_delete`) and 0286 (`procedure_history_update`), so the authoring migration was
  renumbered `0285_job_authoring_assistant.sql` → `0287_job_authoring_assistant.sql` and
  `tests/b4/migration_order.rs` `B4_HIGH` now carries `287`.
- One local compile: `cargo-guard.py build --locked -p agent-api --bins --tests` (exit 0, 6m18s);
  frozen `target/local/bins-ja-fdd3e90b` (`SOURCE_SHA=fdd3e90b`; five bins + `all-tests`).
- Tests from the frozen `all-tests` binary, fresh Postgres 19 + Redis on loopback:
  `authoring` **44 passed; 0 failed** (2642 filtered out); regression filters **all green**:
  `roles` 28, `migration_order` 15, `schema` 107, `design_antidrift` 3, `jobs::` 31, `b4::usage` 7,
  `release_target::` 11, `knowledge_kinds` 34 (236 passed; 0 failed).
- Live browser acceptance on the merged tree with the frozen bins, fresh journey
  (`PS_DB_SUFFIX=_e2e PORT_BASE=200 scripts/local/web-e2e.sh --bin <frozen> 'e2e/authoring\.spec\.ts$' --project=desktop`):
  **SMOKE PASSED 7/7**, **authoring.spec.ts 1 passed** (0 console errors). The spec was tightened:
  the waiver response must carry `question.state`, the accept summary must carry `key` + `label`,
  and the portfolio response must include `combine` (≥2 job ids, evidence) and
  `low_volume_duplicate` — asserted on the API body and on the rendered cards (`Combine`,
  `Low-volume duplicate`).
- Gates: web `format:check`, `ci:verify` (1159 files, 0 errors/0 warnings), `npm test` **517/517**
  (main's new tests + this lane's); static gate rustfmt + ast-grep + sqlcheck **4275 prepared,
  0 failed, 31 allowlisted**; `cargo metadata --locked` ok.
- Two read-only final audits (Rust/security; spec/DoD/web) — PASS-WITH-NOTES.
  **One important finding fixed after this session's compile, compile-verified and run in Session 7:**
  tool results echo document passages/file names (`classify_industry` evidence, proposals,
  `read_knowledge`), so `engine.rs::tool_result_message` now wraps every result in a
  `<<<tool_result` / `tool_result>>>` fence and neutralises `tool_result`, `untrusted_documents`
  and `untrusted_data_` in any casing inside the result; `AUTHORING_SYSTEM.md` documents the
  fence; new test `engine_tool_result_echoing_a_document_is_fenced` in
  `tests/authoring/session.rs`. Static gate re-run green; the frozen bins/live spec above predate
  this Rust edit and are superseded by Session 7's (`bins-ja-2389441f`, 45/45, live run green).
  Audit notes from Session 6: the negative 415 test (`tests/authoring/files.rs:623`), the
  latest-admin-message race (turn id/text passed in + 409 `turn_in_progress`) and the canonical
  recommendation key were fixed in Session 8; `GET` session/list remain tenant-member readable per
  §5.5 (owner decision). Turn history is re-sent every round within a bounded window (Session 10:
  at most 40 turns / 60k chars, not unbounded).

Session 7 (2026-12-18, HEAD at Session 7 `2389441f`, local only) — verified the Session 6 fence edit:
- `git fetch origin main`: still `c98f2589`, 0 behind; no re-merge needed.
- Static gate on HEAD (fresh sqlcheck Postgres 19, own container): rustfmt, ast-grep, sqlcheck
  **4275 prepared, 0 failed, 31 allowlisted** (1 parameter-type warning); `cargo metadata --locked` ok.
- One local compile: `cargo-guard.py build --locked -p agent-api --bins --tests` (exit 0, 3m49s) →
  frozen `target/local/bins-ja-2389441f` (`SOURCE_SHA=2389441f`; five bins + `all-tests`).
- Tests from the frozen `all-tests` binary (fresh Postgres 19 + Redis, `TEST_DATABASE_URL`/`REDIS_URL`):
  `authoring --test-threads=4` → **45 passed; 0 failed; 2642 filtered out** (24.5 s), including
  `engine_tool_result_echoing_a_document_is_fenced`; regression filters all green: `roles` 28,
  `migration_order` 15, `schema` 107, `design_antidrift` 3, `jobs::` 31, `b4::usage` 7,
  `release_target::` 11, `knowledge_kinds` 34 (**236 passed; 0 failed**).
- Live browser acceptance on the frozen bins, fresh journey (`PS_DB_SUFFIX=_e2e PORT_BASE=200
  scripts/local/web-e2e.sh --bin target/local/bins-ja-2389441f 'e2e/authoring\.spec\.ts$'
  --project=desktop`): **SMOKE PASSED 7/7**, **authoring.spec.ts 1 passed** (2.0 s; 0 console errors).
  This is the first live run with the fence change in the server binary.
- Web unchanged since Session 6 (517/517). Nothing pushed; push/preflight/PR awaits the owner's approval.

Session 8 (2026-12-18, code commit `33a6cbff`, local only) — blockers and pre-existing issues researched and fixed; owner decisions in §5.7:
- Spec alignment: `draft_job_proposal` takes an optional `job` key and emits a `selection` proposal plus up to three `knowledge_kind` proposals for an existing job (accept through `save_target_core` / `bind_core`); `review` scope uses that path; deterministic axis-rule suggestions (`profiles` + `axis_rules` + `Condition::eval`); region sub-layers fold with their parent family tag; `read_knowledge` parses `stage|kind` from `layer_row.key`, excludes tombstones/retired layers and offers pinnable packs only; the classifier is short-circuited for valid admin picks.
- Engine hardening: structured candidates persisted on `authoring_turn.candidates`; 6 tool calls / 6 questions per turn cap; one running turn per session (409 `turn_in_progress`, 5-min stale takeover); just-persisted admin turn passed into the engine (no latest-admin race); conditional question resolution + unique `(session_id, md5(prompt))`; `complete` = at least one proposal and no open blocking question; completion guard always appended while a blocking question is open; persisted assistant text and questions fenced; prompt lists only the real tools (nine at the time; ten after Session 10); attachments-only messages accepted; 21/7/28 split + chat 415 pinned by tests. Migration `0288` carries the hardening (0287 restored immutable; `B4_HIGH` carries 287+288).
- Portfolio: canonical sorted `job_ids`, `evidence.jobs` `{id,key,label}`, combine requires overlapping departments + shared activities/objects, `unbound_knowledge` uses readiness `kinds::leaf_set` + `coverage::leaf_languages` (leaf exists; fed for `tenant_data`; live pack leaves), tests for split / unbound / low-volume / key stability.
- Web: candidate cards + **Use this candidate** pick (`POST /api/authoring/sessions/{id}/proposals {industry, department}` -> `{proposal, session}`); complete/no-proposal chips; scope `Select`; unique question answer names; `<time datetime>`; accessible file input; recommendation job keys; `Select.svelte` listbox aria-label `Select options` and `rule-authoring.spec.ts` revert expectation `lte` -> `at most` (pre-existing main failures from #114 fixed in this lane).
- Validation at `33a6cbff`: static gate green (rustfmt, ast-grep, sqlcheck **4308 prepared / 0 failed / 31 allowlisted**); one local compile (`cargo-guard.py build --locked -p agent-api --bins --tests`, exit 0, 4m25s) -> frozen `target/local/bins-ja-33a6cbf` (`SOURCE_SHA=33a6cbff`, five bins + `all-tests`). From the frozen test binary: `authoring` **63 tests: 62 passed, 1 failed** — the failure `authoring::portfolio::low_volume_duplicate_and_canonical_key_stability` was a test-fixture SQL bug (`agent_case` insert missing `draft_rev`, violating `agent_case_env_design_check`), fixed in the test source **after** the compile (`draft_rev = 0`) and awaiting Session 9 verification; all other new tests (candidate persistence, attachments-only, 409 turn_in_progress, tool/question caps, completion guard, read_knowledge, review scope, existing-job proposals, axis/region, unbound readiness, role gates, 415/counts) passed. Regression filters `roles`, `migration_order`, `schema`, `design_antidrift`, `jobs::`, `b4::usage`, `release_target::`, `knowledge_kinds`: **235 passed; 0 failed** (the 0287+0288 fresh/production orders validated). Live e2e on the fresh bins, fresh journey (`web-e2e.sh --bin target/local/bins-ja-33a6cbf 'e2e/(authoring|rule-authoring)\.spec\.ts$' --project=desktop`): **SMOKE PASSED 7/7**, `authoring.spec.ts` 1 passed, `rule-authoring.spec.ts` 1 passed. Web `format:check`, `ci:verify` (1159 files, 0 errors/0 warnings), `npm test` **519/519**. Nothing pushed; push/preflight/PR awaits owner approval.

Session 9 (2026-12-18, code commit `a910116f`, local only) — blockers and pre-existing issues resolved; full local validation:
- Web usage gap fixed: `UsageSource.key` gains `'authoring'`; `FundingLanes.svelte` shows `tenant usage · no turns` for non-generator null-turns sources.
- Test harness: testcontainers fallback tag `postgres:18-alpine` → `19-alpine` (`tests/common/mod.rs`, comment in `tests/b3/sources.rs`); `compose.local.yml` shm_size 1g; Session 9's own test Postgres ran with `--shm-size=1g` (b3::sources green in the full suite).
- `tests/frappe_people_ops.rs` registered in `tests/all.rs` (formatted); its 5 tests pass in the full suite.
- Full desktop e2e exposed two suite interactions: (1) the authoring session's leaf store is a second root store tree, so `eval.spec.ts` `openEval` now picks the journey's `ps-shipping` tree when the selector is shown; (2) `stack.ts::viewAsOnly` now waits for the role checkboxes (GET /api/roles) before unchecking — without that the view-as PUT sent all roles. Repeated journeys into the same e2e DB also accumulated cross-tenant connector instances (P17 duplicate key), cleared by `platform-stack.sh reset`; on a fresh DB the suite is green.
- Validation at `a910116f`: `origin/main` `c98f2589` (0 behind). Static gate rustfmt + ast-grep + sqlcheck **4308 prepared / 0 failed / 31 allowlisted** (own fresh Postgres 19, 1g shm); `cargo metadata --locked` ok. Web `format:check`, `ci:verify` (0 errors/0 warnings), `npm test` **519/519**. One local compile (`cargo-guard.py build --locked -p agent-api --bins --tests`, exit 0, 1m13s) → frozen `target/local/bins-ja-a910116f` (`SOURCE_SHA=a910116f`, five bins + `all-tests`). From the frozen binary (fresh Postgres 19 `--shm-size=1g` + Redis): `authoring --test-threads=4` **63 passed, 0 failed**; `frappe_people_ops` **5 passed**; **full suite `all-tests --test-threads=4` → 2707 passed; 0 failed; 3 ignored** (2013 s). Live e2e on the frozen bins, fresh journey + reset DB (`web-e2e.sh --bin .../bins-ja-a910116f --project=desktop`): **SMOKE PASSED 7/7**, **51 passed, 0 failed, 12 skipped** (2.5 m; incl. `authoring.spec.ts`, `rule-authoring.spec.ts`, `eval.spec.ts`, `b1-live.spec.ts`, `viewports.spec.ts`). The `eval.spec.ts` / `stack.ts` edits are test-only and post-date the compile; they were validated in that live run (committed in `e6ce089b`; the Rust/server evidence and frozen bins are at `a910116f`). Migrations stay 0287/0288 at `a910116f` (Session 10 adds 0289; renumber only on rebase if another 0287/0288/0289 merged first). Nothing pushed; push/preflight/PR awaits owner approval.

Session 10 (2026-12-18, local only, uncommitted working tree on `lane/job-authoring-assistant`; commit at HEAD — see git log) — E1/E2 plus the audit wave:
- E1: model tool `answer_question` added (10 fixed tools in `authoring/engine.rs::TOOLS` + `TOOL_CATALOGUE` + `AUTHORING_SYSTEM.md`); resolves a doubt raised before the turn from the admin's chat text, refuses same-turn questions, attachments-only turns, `waive: true`, unknown/foreign ids (`authoring_question_not_found`) and invalid answers; returns `{question_id, field, prompt, blocking, state, answer}`; `ask_question` shares the 6-question per-turn budget.
- E2: `authoring/synthesis.rs::draft_proposal` appends one `journey_draft` proposal for an existing job; accept (`routes/authoring/synthesis.rs`, JobDesigner) calls `routes/generator_drive.rs::start_tenant_run_tx` inside the accept transaction, stores `{"run_id","job_key"}` in `authoring_proposal.result`, returns `{proposal, run_id, job_key, run}`; errors roll back and leave the proposal open. UI Accept ("Start journey draft"), role/open-question gating, run id + `/admin/jobs/<key>/discovery/runs/<run_id>` link.
- Migration `0289_job_authoring_proposal_result.sql`: `authoring_proposal.result jsonb NOT NULL DEFAULT '{}'`, `authoring_session.turn_token uuid`, `authoring_proposal_target_kind_check` widened to ≤200; `B4_HIGH` is 22 entries (0287+0288+0289; 0287 must run after 0282 because it redefines `agent_tenant_tables()`).
- Turn lease: `store::begin_turn -> ApiResult<Option<Uuid>>`; token-scoped `clear_turn`; `touch_turn` heartbeats (409 `turn_lost`) before each model round, before each tool batch and in the engine's final transaction; `POST …/proposals` claims the same slot, heartbeats before synthesis and clears its token.
- Audit-wave fixes: existing-job proposals fold the job's own `jobs.pins`; selection payload stores draft-time `expected_updated_at` (explicit null refuses if a target row appeared since) → 409 `selection_changed`; `create_job` accept picks the first free key (`base`, `base_2`, …) when the payload has no key; `knowledge_kind` proposals with no actionable binding are not drafted and accept requires store or packs (422); classifier fallback only on 409 `generator_provider_missing` (503 propagates); pinnable-pack suggestions capped at 50; inline uploads insert a `knowledge_upload` row for the leaf store (failed refresh sets the file `error`, stored clears it); refresh fails stale job-less ingesting rows (>10 min) and 404 jobs; `AuthoringLlm::resolve_db` resolves platform-owned tenants via the generator's internal provider path; `read_knowledge` escapes LIKE metacharacters; `documents_message` neutralises all fence markers in files and evidence; prompt caps (classify ≤30 passages / 40k chars round-robin; documents message ≤50 artifacts, evidence JSON ≤8000 chars; history replay ≤40 turns / 60k chars); `MAX_NOTE_CHARS` 8000; `draft_proposal_route` validates the pair (422 `invalid_candidate`), refreshes artifacts, dedupes an open `create_job` for the same pair and accepts optional `industry`/`department` (`job` required in review scope; `{job}` alone derives the pair); accept checks state and open questions before the pack-listing prefetch; attachment DB errors no longer masquerade as 422.
- Web: per-session send/draft/chips isolation, disabled-state fixes, per-kind accept role gating, unique aria-labels, upload in-flight counter, tool-call details, attachment names in transcript, ingest auto-poll, local accept response apply, created job key/label link, journey run link, review scope hides the candidate pick, picked state derived from open proposals, read-only portfolio error path, `isEmptyUsage` counts sources with tokens. Fake LLM: review-scope journey branch, "The answer is ..." chat-answer branch, failure-aware tool-result parsing, zero-score classifier returns `[]`.
- Tests: `tests/authoring/isolation.rs` (tenant-isolation, attachment-ownership, portfolio-isolation), `tests/roles.rs` member-read checks, E1/E2/security/limits/refresh/provider/portfolio tests across `session.rs`, `classify.rs`, `files.rs`, `portfolio.rs`, `synthesis.rs`.
- Validation state (exact): static gate passed at the uncommitted tree (rustfmt, ast-grep, sqlcheck **4452 prepared / 0 failed / 31 allowlisted**); `cargo metadata --locked` ok; web `format:check`, `ci:verify` (1159 files, 0 errors/0 warnings), `npm test` **113 files / 523 tests passed**. Session 10's one local compile (`cargo-guard.py build --locked -p agent-api --bins --tests`) **FAILED** in the test target on one borrow error in a new test (`tests/authoring/session.rs`: `rows` moved before a format use); the library compiled (the error is reported only from test `all`). The one-line fix (`for ... in &rows`, `state.as_str()`) landed AFTER the compile and is **UNCOMPILED/UNRUN**. No frozen bins were produced in Session 10; the last frozen bins are still `target/local/bins-ja-a910116f` (Rust tree at `a910116f`), which do **not** include Session 10 changes. No live e2e was run for Session 10.
- Session 11 must: commit/compile at the Session 10 HEAD (one local compile: `cargo-guard.py build --locked -p agent-api --bins --tests`), fix anything further, run the `authoring` filter and the regression filters (`roles`, `migration_order`, `schema`, `design_antidrift`, `jobs::`, `b4::usage`, `release_target::`, `knowledge_kinds`, `frappe_people_ops`), run live e2e on a fresh journey with fresh frozen bins (`scripts/local/web-e2e.sh`), then ask for push/preflight/PR.
- Deferred/known notes: queued-media promotion (bytes not stored); proposal `dismissed` / recommendation `accepted` states (schema-permitted, no route); batch upload atomicity; 0288 unique index against pre-existing duplicate rows (fresh DBs fine); full turn history bounded window (40 turns / 60k chars) instead of unbounded; `send_message` persists the admin turn before provider resolution.

## 9. Out of scope

Assistant writing job configuration without an admin accept; cross-tenant portfolio analysis; changing the
existing 7-type knowledge upload route or the conversation-attachment allowlist; platform-side template
authoring; cluster/infra changes; new knowledge content authoring. Deferred within the feature: queued-media
promotion (queued files store metadata only, no bytes); user dismissal of proposals and
accepted-recommendation states (schema-permitted `authoring_proposal.state='dismissed'`,
`authoring_recommendation.status='accepted'`, no route yet); atomic batch upload (earlier files persist when a
later one fails); 0288 unique-index behaviour against pre-existing duplicate rows (fresh DBs are fine).

## 10. Verification

- Local compile (one per session): `~/.claude/scripts/cargo-guard.py build --locked -p agent-api --bins --tests` against fresh Dockerized Postgres 19 + Redis (`TEST_DATABASE_URL`, `REDIS_URL`), then run `all-tests authoring` and the regression filters from the built binary. Session 10's one compile failed in the test target on a test borrow error; the post-compile fix was not compiled — Session 11 owns the compile at the Session 10 HEAD.
- Live acceptance: `scripts/local/web-e2e.sh --bin <frozen bins-ja-*> --project=desktop` on a fresh journey (SMOKE + authoring spec); Session 10 produced no frozen bins and ran no live e2e. Frozen bins are only produced by a successful compile; the last are `bins-ja-a910116f`.
- Non-compiling gates: `cargo fmt --all -- --check`, `scripts/static/gate.sh` (ast-grep + sqlcheck), `cargo metadata --locked --format-version 1`, web `format:check` / `ci:verify` / `test`.
- No push, no preflight/CI in this delivery phase (owner instruction); push/preflight/PR is asked for only after Session 11's compile, tests and live e2e are green.

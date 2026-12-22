# Job Authoring Assistant — program index

Tenant-admin chat assistant that analyses a request plus uploaded files, classifies industry and
department with evidence, synthesises a job proposal from platform material, records doubts as
blocking questions, and recommends split/combine for existing jobs. Non-writing: accepting a
proposal calls the ordinary D54 handlers (accepting a `journey_draft` starts the existing tenant
generator run). Scope limit of "fully configure a whole job/agent": a `create_job` accept applies
only the selection (profile, industry, departments, areas, channel, region); knowledge kinds are
only drafted as review-scope proposals (max 3); `journey_draft` is only for existing jobs;
procedures, gates, toolsets, channel bindings and direct business-axis value configuration remain
manual.

## Documents

- [DESIGN.md](DESIGN.md) — owner request, ground truth, design, data model, API, guardrails,
  Gherkin (`@verify ja-*`), INVEST, Definition of Done, out of scope.

## Slices

| Slice | Scope |
|---|---|
| S0 | Contract wave: docs, migration 0287 (created as 0285; renumbered on the Session 6 merge), shared types/store, route + test skeleton, registrations |
| S1 | Sessions, chat turns, questions/waive, bounded tool loop, metering |
| S2 | Chat file upload: 21 inline doc/image types, 7 media types queued, lazy passages |
| S3 | Industry/department classification with layer keys, axis values and evidence |
| S4 | Platform material synthesis, per-field provenance, proposal accept via existing handlers |
| S5 | Read-only portfolio analysis: combine / split / unbound_knowledge / low_volume_duplicate |
| S6 | Web `admin/assistant` area + API wiring + guard/coverage/page-title tests |

Migrations: 0287 (job authoring assistant, S0), 0288 (Session 8 hardening), 0289 (Session 10:
proposal `result`, `authoring_session.turn_token`, wider `target_kind`). The family is 0287 + 0288 +
0289; check `git fetch origin main` before push and renumber if origin/main took any of those numbers.
Push-time state (Session 13): `origin/main` is `c98f2589` (0 behind), main's latest migration is `0286`;
open PRs #161 and #162 add `0287_*`, #167 adds
`0289_*`. If any of those numbers are taken on main at push, renumber the three lane migrations to the
next free consecutive numbers preserving order and update: migration file headers (lines 1–11 of each
file), `B4_HIGH` (array length 22 and values `287, 288, 289`) + comments in
`crates/agent-api/tests/b4/migration_order.rs`, comments naming 0287/0288/0289 in
`crates/agent-api/src/authoring/{mod,store,types,session}.rs`,
`crates/agent-api/src/usage/{emit,report}.rs`,
`crates/agent-api/tests/{roles.rs,b4/usage.rs,common/classes.rs}`, and current-state references in
DESIGN/README. `0287` bytes were edited in Session 1 (local only, `ledger_id uuid → bigint`) and its
header renamed `0285 → 0287` at the Session 6 merge; `0288` and `0289` have single-add history. No
production or pre-prod DB has applied 0287–0289. 0288 upgrade caveat: besides its unique prompt index,
its new CHECK constraints on `authoring_question.answered_by` / `authoring_proposal.accepted_by`
(non-blank, ≤256) also fail on a DB that already ran 0287 and holds empty/over-long values; fresh DBs
and a `0286 → 0289` upgrade are fine (verified in Session 13 on a scratch Postgres 19: fresh apply of all
186 migrations passed, and the `0001..0286` then `0287`/`0288`/`0289` upgrade path passed).

## Delivery state

Frozen bin dirs named `target/local/bins-ja-*` below are historical build artefacts from the
retired local-compile workflow; local Rust compilation is retired and `preflight.yml` is the
compile/lint verdict.

- 2026-12-17 Session 1: historical branch `lane/job-authoring-assistant` (since merged, local only). S0: docs, migration 0287, `authoring/types.rs`,
  `authoring/store.rs`, `authoring/llm.rs` (tenant generator provider client), prompt contract,
  route/test skeleton and registrations. Slices S1–S6 implemented in parallel in one shared
  worktree (web area `admin/assistant` wired; web `format:check`, `ci:verify` 0 errors, `npm test`
  454/454 passed). Static gate passed (fmt, ast-grep, sqlcheck 4229 prepared / 0 failed). Its one
  local compile stopped in the library at `routes/jobs.rs::create_blank_core` (E0596 `&mut tx`
  reborrow); fixed with `mut tx`.
- 2026-12-18 Session 2: review follow-ups landed — classification calls metered (and every engine
  round metered per call via `chat_raw`, before answer parsing); proposals carry derived
  `open_question_ids`/`waived_question_ids`; `create_job` accept applies the full selection incl.
  `areas`/`dimensions.channel` through `save_target_core` (one ledger row, summary `draft_rev`
  refreshed); accept route is `ANY_OF` with an early role check (`missing_role: tenant_admin` for an
  observer) and per-kind owning role; first inline upload binds the leaf store synchronously
  (`authoring/ingest.rs::bind_leaf_store`, 503 on strata failure, no 409 on a fresh session);
  `draft_proposal` takes the admin-preferred `(industry, department)` from `draft_job_proposal`
  args; fences neutralise document-supplied markers in both engine and classify; `suggest_config`
  removed from the advertised tools; prompt appends only the identity rule. Tests tightened:
  doubt accept-guard (409 `open_questions`, 200 after waive), proposal-level question state,
  admin-pick, first-upload bind + strata failure, ja-scope.1 parsed candidates, engine-path
  ja-files.3 injection test, queued-reason text, per-kind role gate; `tests/roles.rs` `ANY_OF`
  entry; web proposal type gains the derived question arrays.
  **Session 2's one local compile succeeded** (library + `all` test binary, fresh Postgres 19 +
  Redis): `authoring` filter **40 passed, 2 failed, 2638 filtered out**. Both failures are
  test-assertion mismatches, not implementation defects:
  `classify.rs` (at the Session 2 tree) expects `"never instructions"` across a line break in the prompt;
  `session.rs` (at the Session 2 tree) expects `"TOOL RESULT for create_job"` where the engine now correctly labels an
  unknown tool `"TOOL RESULT for unknown"`. Details and fixes in DESIGN.md §8. Nothing else red.
  Web checks re-run green (454/454); static gate green (sqlcheck 4261 prepared / 0 failed).
- 2026-12-18 Session 3: fixed only the two test assertions (whitespace-normalised prompt match in
  `classify.rs`; `"TOOL RESULT for unknown"` + no `create_job` label in `session.rs`), no production
  change. Static gate green (rustfmt, ast-grep, sqlcheck 4261 prepared / 0 failed); `cargo metadata
  --locked` ok. Session 3's one local compile (`cargo-guard.py test -p agent-api --test all authoring
  --locked -- --test-threads=4`, fresh Postgres 19 + Redis) → **42 passed; 0 failed; 2638 filtered
  out** (48.5 s), both `ja_files_3` tests green. All ten `@verify` scenarios pass. Nothing pushed;
  awaiting the owner's push/preflight/PR decision.
- 2026-12-18 Session 4: three read-only reviews over the assembled branch (core Rust, existing
  handler diff, spec/web conformance) and fixes at `cbd4ab50` — case-insensitive fence
  neutralisation; real `read_knowledge {kind?, query?}` (leaf-store search via `query_leaf_set`,
  errors propagated); metering of null-content model answers; provider DNS/netguard moved out of
  the transaction; answered/waived questions shown to the model and not re-asked; session-row
  locks for turn ord and first-upload store creation; portfolio error propagation, savepoint grid
  load, stale recommendations closed; retired templates excluded from classification; accept
  role-check ordering and 404-before-503; `authoring` usage reported apart from staff chats; web
  Accept gating, `journey_draft` Accept hidden, portfolio error Callout fixed, upload reload. Docs
  reconciled (DESIGN §3, §5.1, §5.4, §5.7). One local compile: `authoring` filter **44 passed; 0
  failed**; regression filters from the same binary **527 passed; 5 failed** — 4 `b3::sources`
  were Docker `/dev/shm` exhaustion (pass 4/4 serially), 1 real
  (`b4::migration_order` needed `285` in `B4_HIGH`, edited after the compile, verified in Session
  5). Static gate, metadata, web checks green.
- 2026-12-18 Session 5 — live browser acceptance on the local platform stack. One local compile
  (`cargo-guard.py build --locked -p agent-api --bins --tests`, 4m38s) → frozen
  `target/local/bins-ja-47c43a3d` (`SOURCE_SHA=47c43a3d`); `migration_order` from the fresh test
  binary **15 passed; 0 failed** (the `B4_HIGH` `285` fix is verified). Fake LLM gained deterministic
  authoring engine + classify branches (`scripts/local/kc-fake-llm.mjs`, existing branches
  unchanged); `scripts/local/ps-lib.mjs::customerChat` sends the R-03 `message_id` (stale harness
  helper — the smoke was failing `invalid_message_id` on main before this). New Playwright spec
  `web/tests/e2e/authoring.spec.ts` (+ `fixtures/authoring/shop.txt`): tenant admin creates a
  session, attaches a document, sends a natural request, sees classification + blocking question,
  waives it, drafts and accepts the `Create job` proposal (job `customer_service` created with a
  ledger id, in `GET /api/jobs`), runs Portfolio analysis. Run on `web-e2e.sh` (PORT_BASE 200):
  **SMOKE PASSED 7/7**, **authoring.spec.ts 1 passed** (0 console errors, portfolio returned
  `combine` + `low_volume_duplicate`). Re-run on the same `--reuse` journey then answered 409
  `job_exists`; since Session 10's `first_free_job_key` a re-run picks `customer_service_2`
  instead — a fresh journey is still cleaner. Web
  `format:check` / `ci:verify` (0 errors) / `npm test` 454/454 green. Pre-existing main failure
  noted, not ours: `rule-authoring.spec.ts` strict-mode locator (combobox + listbox share the
  label). Nothing pushed; push/preflight/PR awaits the owner's approval.
- 2026-12-18 Session 6 (local only, merged HEAD `fdd3e90b`): merged `origin/main` (`c98f2589`, 10
  commits); resolved the single conflict in `web/tests/unit/coverage.test.ts` (both J27 Surface
  templates and `admin-assistant`, `PAGE_IDS` 68); renumbered the authoring migration 0285 → 0287
  because main took 0285 (`test_case_delete`) and 0286 (`procedure_history_update`), and updated
  `B4_HIGH` to 287. One local compile (`cargo-guard.py build --locked -p agent-api --bins --tests`,
  exit 0) → frozen `target/local/bins-ja-fdd3e90b` (`SOURCE_SHA=fdd3e90b`, five bins + `all-tests`).
  From the frozen test binary (fresh Postgres 19 + Redis): `authoring` **44 passed; 0 failed**;
  regression filters `roles` 28, `migration_order` 15, `schema` 107, `design_antidrift` 3,
  `jobs::` 31, `b4::usage` 7, `release_target::` 11, `knowledge_kinds` 34 — **236 passed, 0
  failed**. Live acceptance on the merged tree with a fresh journey: smoke 7/7, `authoring.spec.ts`
  1 passed (spec tightened: waiver/accept response fields + portfolio `combine`/`low_volume_duplicate`
  kinds and rendered cards). Web `format:check` / `ci:verify` (0 errors) / `npm test` **517/517**;
  static gate 4275 prepared / 0 failed / 31 allowlisted; `cargo metadata --locked` ok.
  Two read-only final audits: PASS-WITH-NOTES. Their one important finding is fixed **after** the
  compile (compile-verified and run in Session 7): tool results now carry a `<<<tool_result`/`tool_result>>>`
  fence with fence-marker neutralisation (`engine.rs::tool_result_message`, prompt note, new test
  `engine_tool_result_echoing_a_document_is_fenced`); static gate re-run green. Minor notes recorded
  in DESIGN §8. Nothing pushed; push/preflight/PR awaits the owner's approval.
- 2026-12-18 Session 7 (local only, final HEAD `2389441f`): verified the Session 6 fence edit.
  `origin/main` still `c98f2589` (0 behind). Static gate rustfmt + ast-grep + sqlcheck **4275
  prepared, 0 failed, 31 allowlisted**; `cargo metadata --locked` ok. One local compile
  (`cargo-guard.py build --locked -p agent-api --bins --tests`, exit 0, 3m49s) → frozen
  `target/local/bins-ja-2389441f` (`SOURCE_SHA=2389441f`, five bins + `all-tests`). From the frozen
  test binary (fresh Postgres 19 + Redis): `authoring` **45 passed; 0 failed** (includes
  `engine_tool_result_echoing_a_document_is_fenced`); regression filters `roles` 28,
  `migration_order` 15, `schema` 107, `design_antidrift` 3, `jobs::` 31, `b4::usage` 7,
  `release_target::` 11, `knowledge_kinds` 34 — **236 passed, 0 failed**. Live acceptance with the
  fresh bins on a fresh journey: **SMOKE PASSED 7/7**, **authoring.spec.ts 1 passed** (0 console
  errors). Web unchanged since Session 6 (517/517). Nothing pushed; push/preflight/PR awaits the
  owner's approval.
- 2026-12-18 Session 8 (code at `33a6cbff`, follow-up check/Select/web edits at `a9f7481b`, local only): blockers and pre-existing issues researched, owner decisions
  taken (full spec alignment; structured candidate cards + pick; sessions stay Member-readable for knowledge
  review; fix the pre-existing Select.svelte root cause here). Spec alignment: existing-job `selection` +
  `knowledge_kind` proposals (review scope), deterministic axis-rule suggestions, region sub-layers, candidate
  persistence (`authoring_turn.candidates`) and `POST /api/authoring/sessions/{id}/proposals` pick endpoint,
  hardened portfolio (canonical ids, readiness-mirroring unbound, combine needs shared departments + objects),
  engine hardening (tool/question caps, per-session turn lock 409, conditional question resolution, complete =
  proposal + no open blocking question, fenced persisted text/questions, fixed read_knowledge filter,
  attachments-only send, classifier short-circuit). Migration `0287` restored immutable + new `0288`
  hardening (`B4_HIGH` 287+288). Web: candidate cards/pick, complete/no-proposal chips, filterable scope
  Select, a11y fixes, Select listbox label + rule-authoring label expectation (pre-existing main #114
  regressions). Validation: static gate rendered **4308 prepared / 0 failed**; one compile (`cargo-guard.py
  build --locked -p agent-api --bins --tests`, 4m25s, exit 0) -> frozen `target/local/bins-ja-33a6cbf`
  (`SOURCE_SHA=33a6cbff`); `authoring` filter **62 passed, 1 failed** (the failure was the new low-volume
  test's fixture inserting `agent_case` without `draft_rev`; test fixed after the compile, awaits Session 9
  verification); regression filters **235 passed, 0 failed** (incl. `migration_order` for 0287+0288); live
  fresh-journey e2e **SMOKE PASSED 7/7**, `authoring.spec.ts` 1 passed, `rule-authoring.spec.ts` 1 passed;
  web `format:check` / `ci:verify` (1159 files, 0 errors/0 warnings) / `npm test` **519/519**. Nothing pushed.

- 2026-12-18 Session 9 (Rust/server code and validation evidence at `a910116f`; e2e test edits and docs
  at `e6ce089b`, local only): pre-existing issues fixed — `authoring` added to the web
  `UsageSource` type and `FundingLanes` null-turns label; testcontainers fallback now Postgres 19 and
  `compose.local.yml` shm 1g (test Postgres run with `--shm-size=1g`); unregistered
  `tests/frappe_people_ops.rs` registered and green (5 tests); e2e suite fixes (eval picks the journey
  tree when the authoring session store is a second root; `viewAsOnly` waits for the role catalog; fresh
  e2e DB reset). Validation at `a910116f`: static gate 4308 prepared / 0 failed; web 519/519; one
  compile → frozen `target/local/bins-ja-a910116f`; `authoring` 63 passed; `frappe_people_ops` 5
  passed; **full Rust suite 2707 passed, 0 failed, 3 ignored** (2013 s); live fresh-journey full desktop
  e2e **SMOKE PASSED 7/7, 51 passed, 0 failed, 12 skipped**. The `eval.spec.ts` / `stack.ts` e2e edits
  are test-only, were committed in `e6ce089b` (HEAD), and were what the live run used with the
  `a910116f` frozen bins. Migrations stay 0287/0288 at `a910116f` (Session 10 adds 0289). Nothing pushed.
  This lane also carries the pre-existing main fixes (`Select.svelte`, `rule-authoring.spec.ts`,
  `ps-lib.mjs`, `stack.ts`, `eval.spec.ts`, Postgres 19 test image).
- 2026-12-18 Session 10 (committed `25262ed3` on `lane/job-authoring-assistant`, local only):
  E1 `answer_question` (tenth fixed tool: prior-turn doubts only, admin chat text
  required, never waives) and E2 `journey_draft` emission + accept (starts a tenant generator run in the
  accept transaction, stores `{run_id, job_key}` in the new `authoring_proposal.result`, returns
  `{proposal, run_id, job_key, run}`); migration `0289` (`result`, `authoring_session.turn_token`,
  `target_kind` widened to ≤200; `B4_HIGH` 22 entries); token-scoped turn lease with heartbeats; audit-wave
  fixes (job pins, `expected_updated_at`/409 `selection_changed`, free-key accept, knowledge_kind
  store-or-packs, 409-only classifier fallback, pack cap 50, `knowledge_upload` row, refresh stale
  rows, platform-tenant provider, LIKE escaping, fence neutralisation, prompt caps, `MAX_NOTE_CHARS`
  8000, proposals-route pair validation/dedupe/optional `job`, accept check order, DB-error mapping);
  web fixes (per-session isolation, per-kind accept roles, journey run link, tool-call details,
  auto-poll, read-only portfolio error path); fake LLM review/journey and "The answer is ..." branches;
  tests expanded (`tests/authoring/isolation.rs`, `tests/roles.rs`, E1/E2/security/limits/refresh/
  provider/portfolio). Gates green at the Session 10 tree: static gate (rustfmt, ast-grep, sqlcheck
  **4452 prepared / 0 failed / 31 allowlisted**), `cargo metadata --locked`, web `format:check`,
  `ci:verify` (1159 files, 0 errors / 0 warnings), `npm test` **113 files / 523 tests**. Session 10's one
  local compile (`cargo-guard.py build --locked -p agent-api --bins --tests`) **FAILED** in the test
  target on one borrow error in `tests/authoring/session.rs` (`rows` moved before a format use); the
  library compiled; the one-line fix landed after the compile and was **UNCOMPILED/UNRUN** in Session 10.
  No frozen bins in Session 10 (last frozen bins `target/local/bins-ja-a910116f`, Rust tree at
  `a910116f`); no live e2e. Session 11 (below) compiled and validated this HEAD.
- 2026-12-18 Session 11 (HEAD `30abf39b`, code HEAD `e4b4fd07`, compiled at `74fe7822` on
  `lane/job-authoring-assistant`, local only; `origin/main` `c98f2589`, 0 behind; nothing pushed):
  commits `74fe7822` (pre-compile fixes), `e4b4fd07` (test-fixture fixes after the compile) and
  `30abf39b` (evidence, BDD scenarios, doc corrections, Session 12 handoff). Rust: nullable `job_target.updated_at` baseline (`null`,
  RFC3339 or `{"present":true,"at":null}`, `same_instant`, 409 `selection_changed`); `template_default`
  / `template_default_pinned` propagate DB errors; open-proposal dedupe in `draft_proposal` (newly
  inserted only, duplicates don't consume the 3-per-draft cap); turn-lease checks inside the synthesis
  write tx and engine tool writes; `answer_question` refuses non-boolean `waive`; question ids in the
  model's `QUESTIONS IN THIS SESSION`; `review_pair` iterates all departments; `create_job` accept
  persists `{job_key, job_label}`; inline upload language validation; empty deduped review pick returns
  the open `selection` proposal or 409 `proposal_unchanged`; migration `0289` SQL bytes unchanged.
  Web: truthful queued-media notice, read-only banner, unique answer aria-label, honest attachment-chip
  label, bounded ingest poll note, portfolio error clears stale recommendations, `selectSession` resets
  busy flags, created-job link from persisted result. E3: fake strata serves `GET /api/documents/{id}`;
  `authoring.spec.ts` asserts stored passages + passage evidence unconditionally and exercises the E1
  chat-answer and E2 journey-draft steps. Validation at compiled code HEAD `74fe7822`: static gate
  rustfmt + ast-grep + sqlcheck **4466 prepared / 0 failed / 31 allowlisted**, `cargo metadata --locked`
  ok, web `format:check` / `ci:verify` (1159 files, 0 errors / 0 warnings) / `npm test` **113 files / 523
  tests**. One local compile (`cargo-guard.py build --locked -p agent-api --bins --tests`, exit 0,
  5m01s) → frozen `target/local/bins-ja-74fe7822` (`SOURCE_SHA=74fe7822`, 5 bins + `all-tests`). From
  the frozen binary on fresh Postgres 19 + Redis: `authoring --test-threads=4` **130 passed, 3 failed,
  0 ignored, 2647 filtered out** (117.03 s); the 3 failures were test-side fixtures fixed after the
  compile in `e4b4fd07` (compiled and passed at `a7c01e8d` in Session 12): `read_knowledge_query_matches_like_metacharacters_literally`
  (uppercase control key), `ja_write_existing_job_selection_proposal_and_accept` and
  `selection_accept_refuses_stale_baseline` (NULL fixture `updated_at`). E1/E2 and the new Session 11
  tests passed. Regression filters `roles` 29, `migration_order` 15, `schema` 107, `design_antidrift` 3,
  `jobs::` 31, `b4::usage` 7, `release_target::` 11, `knowledge_kinds` 35, `frappe_people_ops` 5 →
  **243 passed, 0 failed**. Live e2e on the frozen bins, fresh journey (e2e instance reset): **SMOKE
  PASSED 7/7**, **authoring.spec.ts 1 passed (5.0 s)**, 0 console errors; full `--project=desktop` run
  **49 passed, 2 failed, 12 skipped (9.1 m)** — the 2 were `viewports.spec.ts` chunk 1/6 and 4/6 under
  load, re-run individually on the same stack **2 passed (37.0 s)** (Session 9 baseline 51/0/12). At
  Session 11's end the 3 post-compile test fixes were uncompiled/unrun and the full authoring filter was
  not yet re-verified; Session 12 (below) closed both.
- 2026-12-18 Session 12 (code HEAD `33e634a8`, compiled at `a7c01e8d`, final HEAD after its docs commit
  `4b56b485` on `lane/job-authoring-assistant`,
  local only; `origin/main` `c98f2589`, 0 behind; `git merge-tree origin/main HEAD` clean; nothing
  pushed, no PR opened): commits `a7c01e8d` (pre-PR hardening, 17 files), `33e634a8` (Select revert) and
  `4b56b485` (Session 12 docs commit). Rust: answer provenance server-enforced in `answer_question` (normalised answer
  must occur as a whole-word phrase in the normalised current admin message; refusal leaves the question
  row unchanged; `AUTHORING_SYSTEM.md` states it); `review_pair` loads `SelectionOptions` and iterates
  the job's selection departments to the first `valid_pair` (fallback keeps 422 `invalid_candidate`);
  `MAX_PROPOSAL_EVIDENCE = 30` caps proposal evidence round-robin across artifacts; clippy-likely fixes
  for preflight `-D warnings` (`create_blank_core` takes `&mut PgConnection` with `&mut *tx`; iterator
  loop; fewer clones; test `needless_collect`/`explicit_iter_loop`). Tests added:
  `answer_question_requires_the_answer_to_come_from_the_admin_message`,
  `review_scope_review_pair_skips_an_unusable_department`, `draft_proposal_evidence_is_capped`
  (2 artifacts × 25 passages → exactly 30 entries, 15 each) + three `answer_question` test messages
  adjusted to contain their answer. Web: failed send reloads the session (persisted admin turn visible)
  with toast prefix "Send failed"; `acceptAriaLabel` context `detail · target`; `viewError`/`recError`
  Callouts `role="alert"`; per-session `uploadsBy` map; mid-batch upload failure reconciles chips by
  `file_name`; usage KPI note "conversation-turn tokens"; `QUEUED_NOTICE` says bytes are not kept or
  ingested yet; `areas/authoring.ts` header comment; `selectSession` clears `recs` with `recError`;
  `Select.svelte` left at static `aria-label="Select options"`. Local fakes/e2e: `kc-fake-llm.mjs`
  review branch sends `read_job {job: key}` and falls back to raw key scanning on an 8000-char
  truncated result; `eval.spec.ts` waits for `/api/knowledge/stores` around `signIn` before the
  store-tree selector. Validation at `a7c01e8d`: `scripts/static/gate.sh` rustfmt + ast-grep + sqlcheck
  **4471 prepared, 0 failed, 31 allowlisted, 1 parameter-type warning** (354 non-literal, 45
  DDL/multi-statement skipped), `cargo metadata --locked` ok; web `format:check` ok, `ci:verify`
  **1159 files, 0 errors / 0 warnings**, `npm test` **113 files / 523 tests passed** (re-run after the
  Select revert). One local compile (`cargo-guard.py build --locked -p agent-api --bins --tests`,
  exit 0, 214 s) → frozen `target/local/bins-ja-a7c01e8d` (`SOURCE_SHA=a7c01e8d`, 5 bins +
  `all-tests`); only the benign linker note `__eh_frame section too large` on test `all`. From the
  frozen `all-tests` on fresh Postgres 19 (`--shm-size=1g`, own container) + Redis:
  `authoring --test-threads=4` **136 passed, 0 failed, 0 ignored, 2647 filtered out (60.27 s)** (133
  from Session 11 + 3 new tests; the Session 11 `e4b4fd07` fixture fixes compiled and passed);
  regression filters `roles` 29, `migration_order` 15, `schema` 107, `design_antidrift` 3, `jobs::` 31,
  `b4::usage` 7, `release_target::` 11, `knowledge_kinds` 35, `frappe_people_ops` 5 → **243 passed,
  0 failed**. Live e2e on the frozen bins (web from the `33e634a8` tree), fresh journey: authoring-only
  run **SMOKE PASSED 7/7**, `web/tests/e2e/authoring.spec.ts:75` **1 passed (6.6 s)**, 0 console
  errors; then stack stopped, e2e DBs reset (`platform-stack.sh down` + `reset` using the e2e
  `PS_LOCAL_DIR`), fresh boot, full `--project=desktop` run **SMOKE PASSED 7/7, 51 passed, 0 failed,
  12 skipped (2.8 m)** (Session 9 baseline 51/0/12), including `authoring.spec.ts` and
  `rule-authoring.spec.ts`. Honest notes: an intermediate full desktop run on the same bins gave
  50 passed / 1 failed — `rule-authoring.spec.ts` failed with a Playwright strict-mode violation
  because naming the shared `Select` listbox `<ariaLabel> options` duplicated the combobox's
  accessible name (`getByLabel('Condition comparison')` matched both); reverted in `33e634a8` to the
  Session 8 static `aria-label="Select options"` (deliberate shared-widget tradeoff). `review_pair`
  picking a valid department still chains the job's current departments into the proposed selection (a
  stale unusable department stays listed until the admin edits it; recorded minor note, not deferred
  work). Migrations remain `0287`–`0289` at `a7c01e8d`; `0287` bytes were edited in Session 1 (local
  only) and renamed `0285 → 0287` at the Session 6 merge before any shared/prod DB applied them; no
  production or pre-prod DB has applied 0287–0289. The e2e stack was stopped and its containers
  removed; nothing pushed. Session 13 (below) was the fix/audit wave instead of the push; the push
  checklist moved to Session 14.
- 2026-12-18 Session 13 (compiled at `c59ac796`, HEAD before the docs commit `71121924` on
  `lane/job-authoring-assistant`, local only, nothing pushed; starting HEAD `4b56b485`, `origin/main`
  `c98f2589`, 0 behind, merge-tree clean; frozen `target/local/bins-ja-c59ac796`, `SOURCE_SHA=c59ac796`,
  5 bins + `all-tests`): commits `c59ac796` (Session 13 pre-PR fixes, 23 files; the session's one local
  compile was at this code tree) and `71121924` (test-only fixture fix after the compile; crates diff
  `c59ac796 → 71121924` is the single test file `crates/agent-api/tests/authoring/synthesis.rs`).
  Rust fixes (`c59ac796`): `authoring/llm.rs` the `PendingLlm` field named `internal` renamed
  `is_internal` (clears the `scripts/ci/no-private-refs.sh` hard rule on a dotted `internal` field
  access; no allowlist change);
  `routes/generator_drive.rs` restored the `is_slug` bound (`job_key` ≤ 41) on `start` and
  `start_tenant_run_tx` (422 `invalid_input`, no 500 from `generator_run_keys_check`);
  `routes/authoring/files.rs::ensure_leaf_store` atomic candidate allocation (`INSERT ... ON CONFLICT
  (tenant_id, key) DO NOTHING RETURNING id`) across 8/16/32 hex candidates; `authoring/engine.rs`
  turn-lease `touch_turn` refreshed before EACH tool call (not once per batch) and `persist_question`
  marks the prompt seen only after commit; `authoring/synthesis.rs` `journey_draft` description excludes
  passage/artifact evidence (stored evidence unchanged) and `tenant_data` knowledge kinds require a
  session leaf (packs alone no longer draft them); `routes/authoring/synthesis.rs` job-derived pair only
  in review scope (create scope with only `{"job":...}` → 422 `invalid_candidate`) and create-scope
  dedupe returns the matching open `create_job` (not any selection/first open; else 409
  `proposal_unchanged`); `authoring/session.rs` rejects NUL bytes in title/message/answer (422
  `invalid_title` / `invalid_message` / `invalid_answer`); `authoring/portfolio.rs` module doc updated
  (evidence errors propagate, never degrade to 0); clippy `-D warnings` predicted fixes. Tests: new
  `synthesis.rs` tests `knowledge_kind_tenant_data_with_pinnable_pack_still_requires_session_leaf`,
  `journey_draft_description_excludes_document_passages`,
  `draft_proposal_route_create_job_dedupe_returns_create_job_not_selection`,
  `create_scope_job_only_pick_is_invalid_candidate_and_drafts_nothing`;
  `tests/b8/generator_drive.rs::tenant_run_rejects_a_job_key_longer_than_41_chars`;
  `tests/roles.rs` member GET assertions tightened (`session.id`, questions array);
  `tests/authoring/files.rs` exact 200; `tests/authoring/session.rs::session_and_message_validation_errors`
  extended with NUL title/message 422 assertions. Web: `eval.spec.ts` deterministic root-store selection
  via `Api.as('admin')`; `ACCEPT_ANY_ROLES` helper (`authoring-view.ts`) + assistant page callout title
  "Limited access" vs "Read only"; usage KPI label "Conversation tokens"; `authoring.spec.ts` header
  comment reworded (no customer lookup ids; the admin's own job key names the job for review);
  transcript `role="log"` `aria-live="polite"` `aria-relevant="additions text"`
  `aria-label="Conversation"`; `types/authoring.ts` job comment fixed; queued-media tooltip/comment
  metadata-only wording; proposals card sub wording (ordinary handler or generator run for a journey
  draft); `selectSession` keeps tenant-wide portfolio `recs`/`recError` and chips moved to per-session
  `chipsBy`. `71121924` fixed the new `tenant_data` pack test fixture ordering (`knowledge_pack` row had
  been inserted before the layer declared `stage_knowledge_kind`, `pack_kind_undeclared`; now inlines
  `job_on_newest_template_with_kind` steps with the pack row between the kind row and the layer tag);
  this edit post-dates the compile and is UNCOMPILED/UNRUN locally. Validation: static gate baseline at
  `4b56b485` sqlcheck 4471 prepared / 0 failed / 31 allowlisted; after the fix wave at `c59ac796`
  **4473 prepared / 0 failed / 31 allowlisted**, 1 parameter-type warning (354 non-literal, 45 DDL
  skipped); `cargo metadata --locked` ok; static gate passed again after `71121924` and after fmt;
  `scripts/ci/no-private-refs.sh` exit 0 (was exit 1 on `authoring/llm.rs:95` before the rename);
  betterleaks 1.10.1 directory scan: no leaks found. Web CI-parity at HEAD: `format:check` ok, `lint` ok,
  `ci:verify` 1159 files 0 errors/0 warnings, `npm test` 113 files / 523 passed, `build` ok,
  `npm audit --omit=dev --audit-level=high`: 0 vulnerabilities. One local compile
  (`cargo-guard.py build --locked -p agent-api --bins --tests`, exit 0, 3m55s, only benign linker note
  `__eh_frame section too large`). From the frozen `all-tests` on fresh Postgres 19 (`--shm-size=1g`) +
  Redis: `authoring --test-threads=4` **139 passed, 1 failed, 2648 filtered out (52.57 s)** — the 1
  failure was the new `tenant_data` pack fixture ordering fixed at `71121924` post-compile
  (uncompiled/unrun); the filter matches 140 tests (109 authoring-module + 27 pre-existing at
  `a7c01e8d` = 136; Session 13 adds 4 new tests). Regression filters `roles` 29, `migration_order` 15,
  `schema` 107, `design_antidrift` 3, `jobs::` 31, `b4::usage` 7, `release_target::` 11,
  `knowledge_kinds` 35, `frappe_people_ops` 5 → **243 passed, 0 failed**; `b8::generator_drive` **31
  passed, 0 failed** (includes the new long-key test). Total tests in the binary: 2788. Live e2e on the
  frozen bins, fresh journey: **SMOKE PASSED 7/7**; `web/tests/e2e/authoring.spec.ts:76` (line moved
  from 75 by the header comment) **1 passed (3.5 s)**, 0 console errors, exit 0; then e2e stack down +
  reset + fresh boot, full `--project=desktop` run: **51 passed, 0 failed, 12 skipped (2.6 m)**, exit 0.
  Migration DB verification (scratch Postgres 19): fresh apply of all 186 migrations
  (`psql --single-transaction` per file) passed; upgrade path `0001..0286` then `0287`, `0288`, `0289`
  passed; `agent_tenant_tables()` = 0282 list (148) + exact six authoring tables (154); RLS smoke as
  `agent_app` shows tenant isolation; all six tables RLS + `tenant_isolation` policy + `agent_app`
  grants; `usage_event_source_check` has 7 sources incl. `authoring`; `B4_HIGH` `[i64; 22]` with 287,
  288, 289. Audit wave (8 read-only agents) found no blockers; remaining documented deviations/notes in
  DESIGN §8 Session 13/§9 and §5.2/§5.5/§5.6 (scope limit; extended 0288 upgrade caveat; document
  passages are classification/evidence, not field extraction; suggestions informational except
  selection/`knowledge_kind` accept, axis suggestions have no accept path; assistant may draft from the
  top candidate when the admin has not picked; portfolio `split` = ≥2 departments and ≥2 distinct
  activity stage prefixes; `ja-files.3` is prompt-level defence; member-readable `GET` session lazily
  refreshes artifacts; raw strata ingest error text in `authoring_artifact.error`; session view/turn
  text/attachment list has no pagination cap, model replay capped at 40 turns / 60k chars; review pick
  `{job}` unknown/archived → 422 `invalid_candidate`; archived jobs 404 for tenant generator runs,
  department trimmed; `send_message` persists admin turn before provider resolution; `review_pair`
  proposes a selection chaining current departments). Migrations remain `0287`–`0289`; nothing pushed.
  **NEXT (Session 14)**: push → preflight (one bounded conclusion read) → open the lane PR: `git status`
  clean at HEAD (before docs commit `71121924`; compiled `c59ac796`; frozen
  `target/local/bins-ja-c59ac796`); `git fetch origin main` (expected `c98f2589`) + merge if moved (keep
  `web/tests/unit/coverage.test.ts` both sides as in Session 6); renumber migrations only if taken (open
  PRs #161/#162 add `0287_*`, #167 adds `0289_*`; see the migration note above and the full touch-list
  in DESIGN §8 Session 12); note the `71121924` fixture fix is uncompiled/unrun locally — preflight is
  the compile/lint verdict; re-run `scripts/static/gate.sh` + `cargo metadata --locked --format-version 1`;
  `git push -u origin lane/job-authoring-assistant`; `gh workflow run preflight.yml --ref
  lane/job-authoring-assistant` and read the conclusion once (bounded ≤10 min; first clippy run on
  this branch); open ONE non-draft PR (no `Closes #N` — no GitHub issue exists for this lane) pasting
  the PR body from the Session 13 handoff.

## Decision notes

- 2026-12-17 — owner adopted the design draft's five recommendations; see DESIGN.md §5.7.
- 2026-12-17 — no push, no PR, no preflight during delivery; one local compile per session.
- 2026-12-18 — migration family 0287 + 0288 + 0289; renumber at push time if origin/main took any of
  0287/0288/0289 (check `git fetch origin main` first).
- 2026-12-18 (Session 12) — answer provenance enforced server-side (`answer_question` records only an
  answer present in the admin's message); proposal evidence capped at 30 entries; `review_pair` skips
  unusable departments; migrations still 0287–0289 at compiled code `a7c01e8d`; nothing pushed.
- 2026-12-18 (Session 13) — pre-PR fix wave at `c59ac796` (23 files) + test-only fixture fix at
  `71121924` (post-compile, uncompiled/unrun); audit wave (8 read-only agents) found no blockers;
  migrations remain 0287–0289 (DB fresh/upgrade verification passed on scratch Postgres 19); compiled at
  `c59ac796`, frozen `bins-ja-c59ac796`; nothing pushed — push moves to Session 14.

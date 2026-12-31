# Agent evaluation platform (0315)

An evaluation platform for the agent platform, modelled on conveyor's S19/S20 eval + hillclimb subsystem
(`crates/actions/src/eval/*`, `crates/domain/src/eval/*`, `crates/domain/src/benchmark/mcnemar.rs`). It is scoped
per tenant + job like every other job-design aggregate, builds on the agent platform's own ledgers (`usage_event`)
and people (human-only sign-off decisions), and leaves the strata retrieval eval (`/api/knowledge/eval`) untouched.

## What and why

We need a way to say "version B of this job's behaviour is better than version A, and here is the evidence" without
trusting a single mean, a mutable grader, or a machine's approval:

- **Versioned instruments.** Cases, metrics, graders, judge prompts, prices and the split are frozen under a
  recomputed digest; editing any of them changes the digest and voids every sign-off taken at the old one.
- **Answer key is write-only.** `eval_case.expected` is never selected into an API view; the case view type has no
  field for it, and tests assert the value never appears in a response.
- **Derived, never stored.** The report (means, CI, noise floor, per-tag/split, cost) and climb decisions are
  recomputed in Rust from the rows on every read; spend is summed from `usage_event` at read time.
- **A sign-off a machine can give is not a sign-off.** Deciding a sign-off is `tenant_admin` and the route resolves
  a person's JWT only; a service-account token never reaches it.
- **The held-out wall is access.** `test`-split results and transcripts are visible only to a caller with
  `job_designer` (the approve role in this platform); a round's proposal may not cite a held-out trace id.
- **Hillclimb is a guarded pure machine.** Keep/revert, stopping, triage and comparability live in one pure module
  (`crate::eval::climb`) shared by the routes and the tests; promotion is never automatic.

## Data model (migration `0315_eval_platform.sql`)

Ten tenant+job tables with RLS (`tenant_isolation` + restrictive `job_scope`) and the repo's grant conventions:

- `eval_instrument` — job_id, name, purpose, `subject_kind`, entry_point, model_ref, prompt_ref, inputs_schema,
  status, current_version_id, `split_sha256` / `split_locked_at`, timestamps.
- `eval_version` — instrument_id, ordinal, `digest` (`sha256:` + hex over the instrument digest), split copy,
  `prices` (`{model: {in_cents_per_1k, out_cents_per_1k}}`), `environment_pins`, note. **Immutable**: the app role
  holds SELECT, INSERT only.
- `eval_case` — instrument_id, ordinal, input (object), **expected** (write-only), tags (first = stratum), source,
  gold_provenance, split (`train|test|none`), meta.
- `eval_metric` — key, role (`quality|perf`), kind (`binary|judge|float`), better, label, unit, grader_kind
  (`deterministic|rubric|pairwise|gate_judge|human|none`), grader jsonb, rubric, ordinal. CHECKs: a perf metric is
  ungraded; a rubric/pairwise metric has rubric text.
- `eval_run` — instrument_id, version_id, variant (`baseline|v<N>`), round, mode, reps, case_count, status
  (`queued|running|partial|complete|void|cancelled`), change_md/change_patch/candidate_ref, summary, narrative_md,
  environment, `instrument_digest`, `noise_floor`, `cost_ceiling_cents`. `UNIQUE(tenant, job, instrument, variant)`
  makes start = resume.
- `eval_case_result` — one row per `(run, case, rep)` slot: status `ok|truncated|pending_label`, grade object keyed
  by metric, explanation, served_model, usage, latency, operation/gate ids, judge usage/model, human_score.
- `eval_attempt_error` — **append-only** failed attempts (`failure_class` refusal|harness|serving|timeout|
  served_model_mismatch|grader|gate_error|tool_error); does not share the slot's uniqueness, so a failed attempt
  never occupies a result slot.
- `eval_trace` — one per slot: turns (role-constrained), raw_output (≤ 1 MiB), sha256, bytes. The regrade input.
- `eval_signoff` — gate (`eval_inputs|eval_grading|eval_cost|eval_harness|eval_climb_plan|eval_climb_round`),
  status, `artifact_sha256`, requested_by, decided_by/at, note; partial unique index `eval_signoff_one_pending`
  per (instrument, gate) where pending.
- `eval_climb` — goal jsonb, direction, reps, stopping (`plateau|rounds|manual`), plateau_k ≥ 3, max_rounds, delta > 0,
  off_limits text[], approve_each_round (default true), cost_ceiling_cents, current_round, best_round,
  best_test_score, status, narrative_md. No spend column.

Ledger link: `usage_event.source` gains `'eval'`; `usage_event.eval_run_id uuid` with
`CHECK ((source = 'eval') = (eval_run_id IS NOT NULL))` and a partial index. Eval model calls meter with `use` =
`eval_subject | eval_judge | eval_failed`; spend is priced at read time (`eval::report::price_usage`), and an
unpriced row is counted, never free. Every new table is listed in `agent_tenant_tables()` (children before parents)
and in `tests/common/classes.rs`.

## Module `crates/agent-api/src/eval/`

- `mod.rs` — vocabularies, `sha256_hex`, `json_sha256`, `InstrumentDigest` + `instrument_digest` (cases sorted by
  ordinal/id, metrics by ordinal/key, judge prompt hashes, prices, environment pins, split hash).
- `split.rs` — deterministic stratified split by seed + first tag (SHA-256 ordering); every stratum of ≥ 2 has both
  sides, a singleton goes train; `split_sha256` is order-insensitive; `means_within_noise` (`1/sqrt(n·reps)`).
- `grade.rs` — pure deterministic graders shared by runner, tests and future audit controls:
  `exact | contains | label | regex | schema | field | routing | handover | grounded | tool_called | gate_verdict |
  no_leak` (grounded reuses `knowledge::citations::cited`; no_leak reuses `audit::scrub`). Grade detail never echoes
  the answer key. Strict judge-verdict parser `{score ∈ [0,1], explanation non-empty}` (exactly those two keys); a
  malformed/truncated verdict is a `grader` failure, never a zero. `check_judge_not_subject` (case-insensitive).
- `judge.rs` — rubric and pairwise prompts (adapted from conveyor `eval_judge_{rubric,pairwise}_v1.md`), pinned
  hashes folded into the digest, temperature 0 / 1024 tokens, message builders.
- `report.rs` — derived report: per-case mean-of-means (uneven reps never over-weight a case), `truncated` and
  `pending_label` excluded from means and counted apart, 95 % normal CI over case means, noise floor over the
  headline quality metric's test-split cases (fallback: all graded), headroom, per-tag and per-split breakdown,
  failed attempts by class, cost from the usage ledger.
- `climb.rs` — pure core: `Goal`/`Hold`/`Prediction`/`BucketReport` parse+validate, `keep_or_revert` (held-out
  test mean headline, train corroboration, the one-off rule, holds, cost goal), `stopping_reached` (plateau k ≥ 3,
  rounds, manual), `triage_required` / `content_round_refused` (after 2 flat rounds buckets required; after 3 flat
  rounds content refused; a categorisation round counts toward the streak, never resets it), `delta_above_floor`,
  `comparable` (version/digest/split refusal), `paired_delta_ci`, `exact_mcnemar` / `pair_maps`, `resolved`, the
  cost-walk lever order (`model_choice → prompt_audit → retrieval_effort → instruction_climb → joint_confirm`).
- `store.rs` — SQL data plane + subject path + inline executor:
  - `execute_slot` is the one subject entry point; this slice implements the deterministic `scripted` subject
    (`input.subject_output` / `subject_output_by_round`, `subject_error`, `fail_attempts`, `truncated`). Other
    subject kinds (`chat_turn`, `gate_point`, `prompt`, `instructions`, `knowledge_retrieval`, `release`) are
    declared in the model and refused at run start with `422 subject_not_wired`.
  - `execute_run` runs every unfilled `(case, rep)` slot inline: skip filled slots (start = resume), failed subject
    or grader attempts append `eval_attempt_error` (never a slot), success stores the trace and grades every metric.
  - `execute_regrade` re-grades the source run's stored `eval_trace.raw_output` under a new version — no subject
    call, no new usage.
  - `readiness` — recomputed digest + missing list (`version`, `cases`, `metrics`, `split`, `eval_inputs`,
    `eval_grading`); there is no `ready` status.
  - `settle_climb` — recomputes every round's decision/pattern/flat streak/spend from the runs, persisting the
    decision on each run's summary; `best_of` names the winner; `climb_narrative` writes the final report
    (status table + What moved / What did not / Why / What to do next + winner; applying it stays a person's
    draft → cut → apply action).
- `routes.rs` — `/api/jobs/{job}/evals…` (below).

## Routes

Reads are `JobMember`; writes are `JobRequires<role::JobDesigner>` unless noted; the sign-off decide is
`JobRequires<role::TenantAdmin>` (person-only by construction).

| Method | Path | Role |
|---|---|---|
| GET/POST | `/api/jobs/{job}/evals` | member / job_designer |
| GET/PATCH | `/api/jobs/{job}/evals/{id}` | member / job_designer |
| GET/POST | `/api/jobs/{job}/evals/{id}/cases` | member / job_designer |
| POST | `/api/jobs/{job}/evals/{id}/cases/import` (≤ 200, all or nothing) | job_designer |
| PATCH/DELETE | `/api/jobs/{job}/evals/{id}/cases/{case_id}` | job_designer |
| GET/POST | `/api/jobs/{job}/evals/{id}/metrics` | member / job_designer |
| PATCH/DELETE | `/api/jobs/{job}/evals/{id}/metrics/{key}` | job_designer |
| POST | `/api/jobs/{job}/evals/{id}/split` `{seed?, train_ratio?}` (drawn once; redraw 409 `split_locked`) | job_designer |
| GET/POST | `/api/jobs/{job}/evals/{id}/versions` | member / job_designer |
| GET | `/api/jobs/{job}/evals/{id}/versions/{vid}` | member |
| GET/POST | `/api/jobs/{job}/evals/{id}/runs` | member / job_designer |
| GET | `/api/jobs/{job}/evals/{id}/runs/{run_id}` (run + derived report + attempts) | member |
| GET | `/api/jobs/{job}/evals/{id}/runs/{run_id}/results` (test rows gated) | member |
| GET | `/api/jobs/{job}/evals/{id}/runs/{run_id}/results/{case_id}/{rep}/trace` (test trace gated) | member |
| POST | `/api/jobs/{job}/evals/{id}/runs/{run_id}/regrade` | job_designer |
| GET/POST | `/api/jobs/{job}/evals/{id}/signoffs` | member / job_designer |
| POST | `/api/jobs/{job}/evals/{id}/signoffs/{sid}/decide` | tenant_admin (person only) |
| GET/POST | `/api/jobs/{job}/evals/{id}/climbs` | member / job_designer |
| GET | `/api/jobs/{job}/evals/{id}/climbs/{cid}` | member |
| POST | `/api/jobs/{job}/evals/{id}/climbs/{cid}/round` | job_designer |
| POST | `/api/jobs/{job}/evals/{id}/climbs/{cid}/compare` | job_designer |
| POST | `/api/jobs/{job}/evals/{id}/climbs/{cid}/stop` | job_designer |

Key refusals: `409 eval_not_ready {missing:[…]}` (run and climb start name every missing gate), `409 split_locked`,
`409 signoff_void` (digest changed at decide), `409 gate_pending`, `409 version_unchanged` /
`409 nothing_to_regrade`, `409 climb_open`, `409 plan_pending` / `plan_rejected`, `409 round_in_flight`,
`409 round_terminal`, `409 awaiting_approval` (round resume before its sign-off), `409 plateau` /
`rounds_exhausted`, `409 content_round_refused`, `422 buckets_required`, `422 one_hypothesis`,
`409 change_below_floor`, `422 lever_order`, `422 off_limits`, `422 test_transcript_in_round`,
`409 round_admission_ceiling` / `cost_ceiling_reached`, `422 delta_below_noise {noise_floor}`, `422 subject_not_wired`,
`422 ceiling_unpriceable`. A climb round with `approve_each_round` returns `201` with `queued_jobs: 0` and
`awaiting_approval: <signoff id>` (the round exists and waits; resuming it with `{round: N}` after approval executes
and settles it).

## Sign-offs and readiness

`POST …/signoffs {gate, note?, subject_sha256?, version_id?}` freezes the digest **recomputed from the current
rows** for the version (gating gates `eval_inputs` and `eval_grading` always sign the digest; the recorded gates
`eval_cost` and `eval_harness` may name their own artifact). `POST …/decide {decision, note?}` re-checks the digest
of gating gates (a case/metric edit → `409 signoff_void`), and recomputes the climb plan artifact (goal, stop, delta,
reps, off_limits, ceiling, version) and round artifact (round, variant, change_md, change_patch). One pending
sign-off per (instrument, gate) is enforced by the partial unique index.

A run start requires: a version, cases, metrics, a locked split matching the version, `current digest ==
version.digest`, and `eval_inputs` + `eval_grading` approved at that digest. Every missing item is listed.

## Climb guards

Start: no open climb, goal valid (cost climb needs ≥ 1 hold, direction lower; a quality target is a quality metric
and must not be its own hold; hold metrics must exist), stopping valid (`plateau_k ≥ 3`), `delta ≥ noise floor` for
`test_cases × reps`, ≥ 1 held-out case, readiness gates met, spend ceiling only when the version prices tokens; the
plan sign-off is requested. Round: plan approved; an in-flight round blocks; a complete baseline run of the climb's
version is required; stopping is checked; after 2 flat rounds a categorisation round is required over exactly the
five buckets (`artifact_gap | grader_disagreement | harness | structural | variance`) and after 3 flat rounds a
content round is refused; a content round carries a pre-registered prediction for the climb's target and direction
with `best_case ≥ delta`; the cost lever must be the current one; `change_patch` must not touch an `off_limits`
prefix; climb spend vs the round-admission ceiling; `analysis_trace_ids` must not name a held-out trace. A new round
becomes the next `v<N>` variant; with `approve_each_round` it waits for its own sign-off (201 `awaiting_approval`).
Compare: refuses non-comparable runs (`version | graders | split`), then exact two-sided McNemar over the case
intersection and a paired delta 95 % CI. Stop: settles every round, writes the narrative naming the winner (or
"baseline stands"); never promotes.

## Subjects and phases

**Implemented in this slice (0315):**

- All ten tables + ledger link + tenant-erasure coverage + class registry.
- Instrument/case/metric/version CRUD, write-only answer key, split draw/lock, digest freeze, sign-off
  request/decide/void, readiness naming every gate.
- The inline executor with the deterministic `scripted` subject (including failure/attempt/resume/truncation test
  seams and per-round outputs), deterministic graders, judge-is-not-the-subject guard and strict verdict parser,
  traces, regrade from traces, the derived report, the held-out wall, and the full climb route set with the pure
  core (`keep_or_revert`, one-off rule, holds, cost goal, stopping, triage/refusal, delta floor, comparability,
  McNemar, paired delta CI, lever order, narrative, no auto promotion).

**Deferred to the next phases (documented, not stubbed):**

1. Live subject execution: `chat_turn` through an isolated draft/release test turn (reusing the draft-test turn
   path), `gate_point` replay over the acceptance-suite fixtures, `prompt`/`instructions` overlay compilation. The
   subject path is one function (`store::execute_slot`) and run start refuses unwired kinds.
2. Live judge calls for `rubric`/`pairwise`/`gate_judge` through the tenant `decision_model` / `gate_judge`
   service (the prompts, hashes, verdict parser and model guard are in place; the runner records `grader`
   failures `JudgeNotWired` today).
3. A worker queue for runs (the MVP executes inline in the request); per-case job kinds and dedupe keys.
4. Audit controls and findings (`eval_audit` / `eval_finding`): the deterministic graders are already pure and
   oracle/null gradeable (unit-tested), the audit table/route is not built yet.
5. Test-split cost/latency perf collection from `operation_call` / `gate_evaluation` (the result columns exist and
   are reported as empty).
6. UI (`/admin/jobs/[job]/evals`) and export.
7. Human grading (`human` metrics park results at `pending_label`; a human-score route is not built).

## Reuse vs skip from conveyor

- **Reused:** one eval = one instrument; frozen version + recomputed digest; write-only key; locked stratified
  split; held-out access wall + trace-id check; append-only attempt errors; failure classes; mean-of-means +
  noise floor + CI in Rust; derived cost and report; ledger join key; judge ≠ subject, strict JSON, temp 0;
  sign-off bound to digest + human-only decide; regrade-not-edit; pure climb rules and narrative; no automatic
  promotion; `UNIQUE(variant)` start = resume; partial unique pending sign-off index.
- **Skipped/adapted:** conveyor's action registry / `entry_action` and `approval` table (we use a dedicated
  `eval_signoff` with the human-only decide route); conveyor's `processes.update` promotion (mapped to the agent
  draft → release cut → apply path, by a person); prompt recipe catalogue and `prompt_climb` target pinning
  (the instructions overlay candidate is the phase-2 climb surface); the S09 export plumbing; conveyor's
  `inference_call` ledger (mapped to `usage_event` with `source='eval'` + `eval_run_id`); audit tier-3 LLM review.

## First case bundle

The BDD chat scenarios (`@verify` scenarios of the website-assistant plan/runbook, issues #313/#314 and the
wave1/wave2 stories) are the natural first `chat_turn` case bundle, with tags `locale`, `intent`, `gate`, `routing`
as strata and the Gherkin `Then` clauses as `expected`. Nothing in this PR imports them yet because `chat_turn`
execution is phase 1.

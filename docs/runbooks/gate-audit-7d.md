# 7-day gate audit (read-only)

CALGUARD-3 / CALGUARD-4 of issue #271. One deterministic read-only query over the last 7 days of the live
(`prod`) gate log (`gate_evaluation` + `gate_answer`, migration 0143) for the `active` jobs, per job and
gate. No writes, no DDL, no model calls, no customer or reply text (the gate log never stores it).

- SQL: `scripts/audit/gate-audit-7d.sql` (one `WITH … SELECT`, no `;`).
- Wrapper: `scripts/audit/gate-audit-7d.sh`.
- Self-test: `crates/agent-api/tests/gate_audit_7d.rs` runs the same SQL text (`include_str!`) against a
  fixture database (an active job, an archived job, a `base` layer naming the safety gates, controlled
  `gate_evaluation`/`gate_answer` rows) and asserts every column and every flag.

## Run

```sh
# live, read-only: the SQL goes through the owner's SELECT-only wrapper
# (~/.claude/scripts/agent-prod-select.sh: BEGIN READ ONLY … ROLLBACK, one statement, no write keywords)
scripts/audit/gate-audit-7d.sh

# against a fixture or snapshot database
GATE_AUDIT_DATABASE_URL=postgres://… scripts/audit/gate-audit-7d.sh
```

The wrapper refuses anything but one `SELECT`/`WITH` and runs inside `BEGIN READ ONLY … ROLLBACK`; with a
URL the script does the same itself. Nothing in the SQL writes, so the audit cannot change what it reports.

## Columns (one row per active job × gate asked in the window)

| Column | Meaning |
|---|---|
| `tenant`, `job` | the active job (`jobs.status = 'active'`) |
| `gate` | the question key (`gate_answer.gate`) |
| `safety` | `base` layer `gate_question` row `fields->>'safety'` (current revision); `false` for a tenant question or a gate not in the base layer |
| `verdicts` | `gate_answer` rows of the gate in the window (live evaluations only) |
| `fired` | of those, `fired = true` |
| `fired_handover` / `fired_block` | of the fired ones, those whose evaluation decided `handover` / `block` |
| `failed_open` / `failed_closed` | answers of the gate in evaluations whose `outcome` is `failed_open` / `failed_closed` (the engine logs every asked question unanswered on a failed point) |
| `under_threshold` | answers with `unsure = true` (below the rule's `min_confidence`) |
| `fallback_model` | answers in evaluations whose `model` carries the `(gate_judge unconfigured fallback)` marker — a tenant without a `gate_judge` row fell back to `decision_model` |
| `job_evaluations` | live evaluations of the job in the window |
| `job_handover_decisions` / `job_block_decisions` | of those, the evaluation `decision` |
| `job_failed_open` / `job_failed_closed` | evaluations with that `outcome` |
| `job_fallback_evaluations` | evaluations with the fallback marker |
| `flags` | text[] of anomaly flags, empty when none (below) |

Window: `gate_evaluation.at >= now() - interval '7 days'`, `env = 'prod'` (the playground/draft `test`
rows are excluded), active jobs only. Ordered by `tenant, job, gate`.

## Flags

| Flag | Condition | Why |
|---|---|---|
| `safety_benign_dominated` | `safety` gate, `fired >= 10` and `fired / verdicts >= 0.05` | the gate log has no ground-truth labels, so the proxy is the fire rate: a safety gate is a rare-event gate, and a fire rate at or over 5% over ten or more fires is benign-dominated (measured 2026-12-26 baseline: B8 152/1896 = 8.0%, GCREDS 150/1896 = 7.9%) |
| `handover_spike_24h` | `safety` gate, `handover_24h >= 3` and `handover_24h > 2 × (fired_handover − handover_24h) / 6` | more than twice the gate's own 6-day daily handover rate, at least 3 handovers in the last 24 h — an unexpected spike |
| `gate_judge_fallback` | `fallback_model > 0` | the gate was judged by the `decision_model` fallback, not a `gate_judge` row |
| `failed_closed` | `failed_closed > 0` | the judge timed out or errored and the gate failed closed (handover) |

`handover_24h` is not a column: it is `fired_handover` rows of the last 24 h, computed in the SQL.

## Live judge re-measure (`scripts/audit/measure-gate-judge.py`)

The acceptance suites under `crates/agent-api/tests/fixtures/` are recorded verdicts replayed by a fake judge in
CI; a model change, a prompt edit or a question-row edit after deploy is never measured there. `measure-gate-judge.py`
re-measures the live `gate_judge` model on the same cases with the same prompt, schema, questions map and state
the runtime builds, and reports per gate: benign cases that fired, positive cases that missed, and mismatches
against the recorded `judge` answers.

Each fixture carries the measured contract — `system_prompt`, `prompt_sha256`, `schema`, `questions` (the judge's
questions map in canonical key order), `judge_keys` — and for R1 the per-job `public_texts`. The script refuses to
measure a suite whose `system_prompt` does not hash to its recorded `prompt_sha256` (a prompt or question edit
without a re-measure) and whose schema/questions do not carry exactly its `judge_keys`. The Rust acceptance tests
assert the same contract (builder prompt byte-equal to `system_prompt`, schema equal, `prompt_sha256` equal).

```sh
# the estate inference-router token from the agent secrets (never printed), local-llm is the gate_judge model
TOKEN=$(git -C ../gitops-production show origin/main:clusters/strato/services/agent/secrets.sops.yaml \
  | sops --decrypt --input-type yaml --output-type json /dev/stdin \
  | python3 -c "import sys,json; print(json.load(sys.stdin)['stringData']['INTERACTION_LLM_TOKEN'])")
GATE_JUDGE_URL=https://api.nonagentic.ai/inference-router/api/chat/completions \
GATE_JUDGE_TOKEN="$TOKEN" scripts/audit/measure-gate-judge.py --suite all --out /tmp/gate-judge-measure.json

# one suite, or a few cases
scripts/audit/measure-gate-judge.py --suite it1 --only platform_failed_notice
```

- `--suite p1|gfrustr|it1|r1|all` (default all); `--fixtures DIR`; `--model` (default `local-llm`);
  `--concurrency` (default 2); `--only NAME` (repeatable); `--limit N`; `--out FILE`.
- Exit 0 when every case answered and every recorded judge answer matched; 1 on any error or mismatch.
- Read-only: sends only the fixture's recorded text (synthetic/measured) to the judge model; writes no DB row and
  calls no agent API.

Run it after a `gate_judge` model change, a prompt/question edit, a deploy of the judge path, and before enabling
a model-judged gate; a benign fire or positive miss is a measurement finding, not a pass.

## CALGUARD-4 — after the #270 P1 judge rollout

CALGUARD-4 is a rollout record, not code: once the #270 P1 safety-gate judge is live on the 9 active jobs and
7 days of live traffic have passed, run `scripts/audit/gate-audit-7d.sh`, record its output against the
rollout release, and triage every flagged row (a `safety_benign_dominated` or `handover_spike_24h` safety
gate, any `gate_judge_fallback`, any `failed_closed`). It stays pending in issue #271's DoD until then.

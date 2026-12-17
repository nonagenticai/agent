# Job Authoring Assistant — program index

Tenant-admin chat assistant that analyses a request plus uploaded files, classifies industry and
department with evidence, synthesises a job proposal from platform material, records doubts as
blocking questions, and recommends split/combine for existing jobs. Non-writing: accepting a
proposal calls the ordinary D54 handlers.

## Documents

- [DESIGN.md](DESIGN.md) — owner request, ground truth, design, data model, API, guardrails,
  Gherkin (`@verify ja-*`), INVEST, Definition of Done, out of scope.

## Slices

| Slice | Scope |
|---|---|
| S0 | Contract wave: docs, migration 0285, shared types/store, route + test skeleton, registrations |
| S1 | Sessions, chat turns, questions/waive, bounded tool loop, metering |
| S2 | Chat file upload: 21 inline doc/image types, 7 media types queued, lazy passages |
| S3 | Industry/department classification with layer keys, axis values and evidence |
| S4 | Platform material synthesis, per-field provenance, proposal accept via existing handlers |
| S5 | Read-only portfolio analysis: combine / split / unbound_knowledge / low_volume_duplicate |
| S6 | Web `admin/assistant` area + API wiring + guard/coverage/page-title tests |

## Delivery state

- 2026-12-17 Session 1: worktree `.worktrees/job-authoring-assistant` (branch
  `lane/job-authoring-assistant`, local only). S0: docs, migration 0285, `authoring/types.rs`,
  `authoring/store.rs`, `authoring/llm.rs` (tenant generator provider client), prompt contract,
  route/test skeleton and registrations. Slices S1–S6 implemented in parallel in one shared
  worktree (10 scenario tests written; web area `admin/assistant` wired; web `format:check`,
  `ci:verify` 0 errors, `npm test` 454/454 passed). Static gate passed (fmt, ast-grep, sqlcheck
  4229 prepared / 0 failed).
- Session 1's one local compile failed in the library with one error:
  `routes/jobs.rs::create_blank_core` E0596 (`&mut tx` reborrow in the S4 core refactor). Fixed
  `tx: &mut PgConnection` → `mut tx: &mut PgConnection`, committed **unverified**.
- Session 2: run the one compile (`cargo-guard.py test -p agent-api --test all authoring --locked`
  against fresh Postgres 19 + Redis) and fix what surfaces; review notes still to address:
  classify LLM calls unmetered; `create_job` accept does not apply selection `areas`/channel;
  `ja-doubt.1`/`ja-doubt.2` should assert the proposal reports the open/waived question;
  `ja-files.2` should pin the queued reason text; `ja-files.3` should assert delimiter placement
  and no non-passage evidence from the document; first inline upload on a new session returns
  409 `store_not_bound` until `store_ensure` binds; accept route is gated `tenant_admin` (stricter
  than "owning handler's role" — tenant_admin implies it).

## Decision notes

- 2026-12-17 — owner adopted the design draft's five recommendations; see DESIGN.md §5.7.
- 2026-12-17 — no push, no PR, no preflight during delivery; one local compile per session.

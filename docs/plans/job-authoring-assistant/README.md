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
  `authoring/store.rs`, prompt contract, route/test skeleton and registrations. Slices S1–S6 to
  follow in the parallel wave; single local compile at the end of the session.

## Decision notes

- 2026-12-17 — owner adopted the design draft's five recommendations; see DESIGN.md §5.7.
- 2026-12-17 — no push, no PR, no preflight during delivery; one local compile per session.

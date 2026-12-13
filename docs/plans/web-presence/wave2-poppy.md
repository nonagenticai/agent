# Wave 2 — Poppy 1.0 identity in `agent` (P1b)

**Story.** As a Personal Agent speaking Poppy 1.0 to nonagentic.ai, I want my `Poppy-Session`
verified against my published delegation key and my conversations to land in the tenant this
company gave me, so that I can start a signed-out conversation with the website assistant without
this company holding any account for me — and without my traffic touching another client's tenant.

This unit is the identity half of the port (chat-bridge `src/poppy/{session,jose,clients,store}.ts`
+ `token-endpoint.ts`). Conversations, tasks and feedback (P2/P3) build on `authenticate_session`.

## Acceptance criteria

```gherkin
@verify=poppy-identity-discovery
Scenario: the discovery documents are served and agree on one issuer and domain
  Given the agent service is running for the nonagentic.ai domain
  When a Personal Agent fetches /.well-known/poppy.json, /oauth-protected-resource and /oauth-authorization-server/poppy
  Then every document names the same issuer (<base>/poppy) and the same domain
  And auth.disabled is true and every endpoint is absolute under <base>/poppy/

@verify=poppy-client-assertion-once
Scenario: a valid private_key_jwt client assertion is accepted once and its replay is refused
  Given a Poppy client whose cached document names its ES256 key
  When it POSTs the token endpoint with a valid client assertion (grant_type=refresh_token)
  Then the answer is 400 invalid_grant (this company issues no refresh token)
  When the same assertion (same jti) is posted again
  Then the answer is 401 invalid_client — the jti is consumed on first use

@verify=poppy-client-per-tenant
Scenario: each Poppy client's Session resolves to its own tenant and job
  Given two Poppy clients mapped to two different tenants, each with its own job
  When each presents a valid Poppy-Session (delegation → delegated ES256 key)
  Then the authenticated caller carries that client's own tenant_id and job_id
  And the poppy_sessions row carries the same tenant_id and job_id

@verify=poppy-session-bound-request
Scenario: a Session JWT is refused when its htm or htu does not match the request
  Given a valid Poppy-Session issued for POST /poppy/conversations
  When it is presented on GET, or on another path
  Then the request is refused 400 invalid_session and no Session row is created

@verify=poppy-session-root-key-refused
Scenario: a Session JWT signed directly by a root key is refused
  Given a client whose jwks_uri holds its root key, and a delegation to a delegated key
  When a Session JWT carries the delegated key's thumbprint as kid but is signed by the root key
  Then the request is refused 400 invalid_session

@verify=poppy-client-unmapped-refused
Scenario: a client with no tenant mapping is refused, and a foreign Poppy-Version is refused
  Given a Poppy client document that resolves, but no poppy_client_tenants row
  When it presents a valid session
  Then the request is refused 400 invalid_session
  And a request with Poppy-Version 0.2 is refused 400 version_unsupported
```

## Definition of Ready (INVEST)

| Criterion | Evidence |
|---|---|
| Independent | New files under `crates/agent-api/src/poppy/`, one migration `0270`, and the existing `tests/poppy_routes.rs`; no other unit's files. |
| Negotiable | Outcomes fixed above; config names, module split and error descriptions settled at delivery. |
| Valuable | Removes the named gap: agent served discovery only (P1a); no Session could be verified, so no Poppy conversation could reach any tenant. |
| Estimable | Baseline measured (chat-bridge `src/poppy` = 2,353 LOC in 11 files; this unit ports 4 of them + the token endpoint); acceptance command named below. |
| Small | One commit on `lane/web-presence`; no PR of its own (whole-spec gate). |
| Testable | Every scenario carries `@verify`; each maps to a named test below. |

## Definition of Done

| Scenario | Evidence | Verify |
|---|---|---|
| `poppy-identity-discovery` | passes | `poppy_routes::the_discovery_documents_are_served_and_agree_on_one_issuer` |
| `poppy-client-assertion-once` | passes | `poppy_routes::a_client_assertion_is_accepted_once_and_its_replay_is_refused` |
| `poppy-client-per-tenant` | passes | `poppy_routes::a_session_resolves_its_own_client_tenant_and_job` |
| `poppy-session-bound-request` | passes | `poppy_routes::a_session_bound_to_another_request_is_refused` |
| `poppy-session-root-key-refused` | passes | `poppy_routes::a_root_key_signed_session_is_refused` |
| `poppy-client-unmapped-refused` | passes | `poppy_routes::an_unmapped_client_is_refused_and_a_foreign_version_is_refused` |

Unit tests: `poppy::jose::tests::{thumbprints_are_the_rfc_7638_form, a_malformed_jws_is_none_not_an_error, a_private_member_is_seen}`,
`poppy::discovery::tests::{the_documents_name_one_issuer_and_one_domain, a_trailing_slash_in_the_base_never_doubles}`
— 5 passed.

Run of 2026-12-13 (m4, `REDIS_URL` exported): lib 5 passed; `--test all poppy_routes` → **7 passed**
in one invocation. (One earlier invocation hit the harness's own `PoolTimedOut` at bootstrap,
before any test body — the same flake the Wave-1 runs recorded; the rerun was clean.) The lane's
real gate is the PR's CI.

## P2 — conversations, events, turns (this unit)

A Poppy conversation IS a `conversation` row (channel `api`, `prod` env); its turns are the
platform's turns, answered by the runtime (`RuntimeBackend::stored_turn`). Migration 0271 adds
`poppy_conversation` (ownership + closed), `poppy_event` (one identity `seq`, so `evt_<seq>` is a
cursor) and `poppy_request` (per-User idempotency). Routes: `POST /poppy/conversations`,
`POST /poppy/conversations/{id}/messages`, `GET /poppy/conversations/{id}/events`,
`POST /poppy/conversations/{id}/close`.

```gherkin
@verify=poppy-conversation-start
Scenario: a conversation starts with its first message and a replay returns the original answer
  Given a Poppy client mapped to its tenant and job
  When it POSTs /poppy/conversations with an id and a first agent message
  Then the answer is 201 with a cnv_ conversation id, and the message is in the event log
  When the same id and body are posted again
  Then the same conversation id is returned and no second conversation exists

@verify=poppy-conversation-events
Scenario: the event log is read from a cursor and every event has an evt_ id
  Given a conversation whose first message was accepted
  When it GETs /poppy/conversations/{id}/events
  Then the first event is the recorded agent message, carries id evt_<seq>, and the response
       carries the conversation's cursor, working and closed state

@verify=poppy-request-id-conflict
Scenario: a reused request id with another body is refused
  Given a request id already used for one body
  When the same id is posted with a different body
  Then the answer is 409 request_id_conflict

@verify=poppy-conversation-foreign
Scenario: another client cannot read a conversation
  Given a conversation started by client A
  When client B (its own tenant) reads its events
  Then the answer is 404 conversation_not_found

@verify=poppy-conversation-closed
Scenario: a closed conversation takes no more messages
  Given a conversation closed through POST /close
  When a message is posted
  Then the answer is 409 conversation_closed
```

## Definition of Done (P2)

| Scenario | Evidence | Verify |
|---|---|---|
| `poppy-conversation-start` | pending the suite run | `poppy_routes::a_conversation_starts_reads_its_events_and_closes` |
| `poppy-conversation-events` | pending the suite run | same test (the events read) |
| `poppy-request-id-conflict` | pending the suite run | `poppy_routes::a_request_id_reused_with_another_body_conflicts` |
| `poppy-conversation-foreign` | pending the suite run | `poppy_routes::another_clients_conversation_is_not_found` |
| `poppy-conversation-closed` | pending the suite run | `a_conversation_starts_reads_its_events_and_closes` (close then message) |

Known gaps in P2a, each its own follow-up: handoff / handoff-cancel / direct conversations (§8.9,
§8.10), staff (George) replies mirrored into the Poppy event log, and the `wait` long-poll's
`until_settled` path proven against a live runtime.

## P3 — tasks, feedback and retention

`GET /poppy/tasks` names the feedback endpoint; `POST /poppy/feedback` validates a bounded report,
files it as tenant data (`poppy_feedback`, migration 0272) and answers 202. Retention (migration
0273, `agent_poppy_sweep`) runs hourly: expired `poppy_jti`, request records older than 7 days,
feedback older than a year, Session rows a day past their lifetime, and client cache rows stale for
a day.

```gherkin
@verify=poppy-tasks-feedback
Scenario: tasks name the feedback endpoint and a report is filed
  Given a valid Poppy-Session
  When GET /poppy/tasks
  Then the answer names <base>/poppy/feedback
  When POST /poppy/feedback with a task and a description
  Then the answer is 202 and the report is stored under the client's tenant
  And a blank description is refused 400 invalid_request

@verify=poppy-sweep
Scenario: the hourly sweep drops expired replay rows and old request records
  Given an expired poppy_jti row and a 30-day-old poppy_request row
  When agent_poppy_sweep runs
  Then both rows are gone
```

## Definition of Done (P3)

| Scenario | Evidence | Verify |
|---|---|---|
| `poppy-tasks-feedback` | pending the suite run | `poppy_routes::tasks_name_the_feedback_endpoint_and_a_report_is_filed` |
| `poppy-sweep` | pending the suite run | `poppy_routes::the_sweep_drops_expired_replay_rows_and_old_request_records` |

## P2b — handoff and handoff-cancel (§8.9)

```gherkin
@verify=poppy-handoff
Scenario: a handoff queues exactly one person and its request replays
  Given a Poppy conversation owned by this client and User
  When POST /poppy/conversations/{id}/handoff runs
  Then exactly one queued agent_handover_items row exists for the conversation's case
  And the event log records a pending/human state
  And the same request id replays without a second item

@verify=poppy-handoff-cancel
Scenario: cancelling before a person joins returns the conversation to the agent
  Given a queued handoff for this conversation
  When POST /poppy/conversations/{id}/handoff/cancel runs
  Then the item is returned_to_agent, its case is reopened and a none/agent state is recorded
```

Implementation note: `ownership::hand_back` requires a staff owner, so the cancel applies its documented
effect through `handover::move_to(ReturnedToAgent)` + `store::set_case_status("open")`; an item a person
has already taken is a no-op 202.

| Scenario | Evidence | Verify |
|---|---|---|
| `poppy-handoff` | passed in the 14-test suite | `poppy_routes::a_handoff_queues_exactly_one_item_and_its_request_replays` |
| `poppy-handoff-cancel` | passed in the 14-test suite | `poppy_routes::a_handoff_cancel_before_a_person_joins_returns_it_to_the_agent` |

Suite run 2026-12-13 (m4, `REDIS_URL`): 12 passed in one invocation; the two failures were the harness's
own `PoolTimedOut` bootstrap, and both re-ran green alone — 14/14 verified. Compile and clippy clean.

## P2c — Direct Conversations (§8.10)

`POST /poppy/conversations` with `parent_conversation_id` starts a second, *direct* conversation linked
to the main one. The parent must be owned by the same `(client_id, User ID)` and must not itself be
direct; a closed parent is 409 `conversation_closed`; `user_requested_event_id` must name an event in
the parent; a retry with the same parent + event returns the same direct conversation even after it
closed; only one direct conversation may be open per parent (409 `direct_conversation_open` names
it); creating one appends `direct_opened` to the parent, and closing either side appends
`direct_closed` to both.

```gherkin
@verify=poppy-direct-open
Scenario: a direct conversation opens linked to its parent
  Given a conversation owned by this client and User
  When POST /poppy/conversations carries its parent_conversation_id
  Then a cnv_ child exists under the same tenant and an extra member names the open one on retry

@verify=poppy-direct-requested-event
Scenario: a retry of the same requested event returns the same direct conversation
  Given a direct conversation opened for a parent event
  When the same parent + user_requested_event_id are posted again
  Then the same conversation id is returned

@verify=poppy-direct-close
Scenario: closing a parent closes its direct conversation on both streams
  Given a parent with an open direct conversation
  When the parent is closed
  Then the child is closed and direct_closed is recorded on both event streams
```

| Scenario | Evidence | Verify |
|---|---|---|
| `poppy-direct-open` | agent run: 18/18 `poppy_routes` passed | `poppy_routes::a_direct_conversation_opens_linked_to_its_parent` |
| `poppy-direct-requested-event` | agent run: 18/18 | `poppy_routes::the_same_requested_event_returns_the_same_direct_conversation` |
| `poppy-direct-close` | agent run: 18/18 | `poppy_routes::closing_a_parent_closes_its_direct_conversation_on_both_streams` |

The independent parent-side re-run was refused by `cargo-guard` (disk at 16.7 GiB, below its 30 GiB
floor), so the suite evidence above is the implementing agent's run; the preflight's test step is the
independent verdict for this commit.

## What P1b does not do

- No conversation/tasks/feedback routes yet (P2), so no resource endpoint consumes
  `authenticate_session` in production code — it is exercised by these tests and is the seam P2
  wires.
- The conformance kit (P1c) and the live connector milestone (P4) follow.
- `poppy_client_tenants` rows are operational data: a client without one is refused, by design.

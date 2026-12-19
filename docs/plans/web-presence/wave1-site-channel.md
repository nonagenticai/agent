# Wave 1 — the public site channel and A2UI surfaces (agent)

Delivery item for `nonagenticai/agent`, lane `lane/web-presence`. Owner plan:
`~/.claude/plans/claude-plans-do-a-critical-review-stage-composed-locket.md` (Wave 1). Inventory that
sizes it: `conveyor docs/plans/web-presence/site-parity-inventory.md` (#2383).

## What exists today (measured against origin/main, 2026-12-17)

| part | state | evidence |
|---|---|---|
| public session route | exists, keyed by widget key → tenant/job | `channels/webchat.rs` (`sessions`); `conversations/bindings.rs` |
| per-binding origins | exists, `settings.allowed_origins` | `channels/webchat.rs`; `conversations/bindings.rs` |
| rate limits | exists: 30 msgs/10 min/IP, 10 new visitor ids/hour, 300/min/key, 8 streams/conversation per replica | `channels/webchat.rs` (`IP_MESSAGES`, `IP_NEW_VISITORS`, `WIDGET_MESSAGES`, `MAX_STREAMS_PER_CONVERSATION`) |
| public SSE | exists, `message` frames with kinds `text`, `handover_notice`, `csat_request`, `surface` | `channels/webchat.rs`; `conversations/webchat_stream.rs` |
| SSE replay on the public stream | exists — `Last-Event-ID`/`last_event_id` forwards a `msg/<id>` cursor to core, which replays stored deliveries after it (or the newest deliveries when the last frame was a surface); stored surfaces replay on connect | `conversations/webchat_stream.rs`; `channels/webchat.rs` (`events`, `last_event_id`) |
| surface frames | exists — `kind:"surface"` frames with the cumulative A2UI envelope list and empty text, replayed with stable `srf_<surfaceId>` ids | `conversations/webchat_stream.rs` (`surface_frame`, `published_surface`); `channels/webchat.rs` (`events`) |
| inbound action | exists — `action` on `POST /api/webchat/messages` validated against the conversation's stored surface | `channels/webchat.rs` (`checked_action`); `interaction/a2ui.rs` |
| A2UI envelope logic | exists — `SurfaceAccumulator`, `parse_action`, `validate_action` | `interaction/a2ui.rs` |
| AG-UI adapter | exists — `POST /api/webchat/conversations/{id}/agui` streams AG-UI events and replays stored surfaces as `ACTIVITY_SNAPSHOT` | `interaction/agui.rs`; `channels/webchat.rs` (`agui`) |
| voice | one turn-based JobCaller route, no stream/barge-in | `voice/routes.rs` |

## User story

As a visitor on any of the owner's public sites, I want the chat to draw and update typed surfaces and
to send a button's typed context back as an action, so that the site can show a licence estimate, a
pricing breakdown or a booking step inside the conversation instead of describing it in prose.

## Parts and acceptance criteria

### A1 — the public stream replays from a cursor and carries surface frames

```gherkin
@verify=site-stream-replay
Scenario: a reconnect replays the frames after the cursor
  Given a conversation with three messages on the public stream
  When the client reconnects with Last-Event-ID of the first message
  Then it receives the second and third frames and no earlier frame

@verify=site-surface-frame
Scenario: a surface arrives as its own frame kind
  Given a turn that emits an A2UI createSurface envelope
  When the public stream is read
  Then a frame of kind "surface" carries the surface's cumulative envelopes (whose createSurface names the surfaceId) and empty text
  And text frames carry no markup
```

### A2 — an action is accepted, validated and turned into a typed turn

```gherkin
@verify=site-action-accepted
Scenario: a declared action becomes a turn with typed context
  Given a surface the conversation received with a component declaring event "book_call"
  When the visitor posts that action on POST /api/webchat/messages with the conversation token and session proof
  Then the turn runs, and the model input carries the action's context as data

@verify=site-action-refused
Scenario: an undeclared action is refused, not silently turned into text
  Given a surface whose components declare no event "pay"
  When the visitor posts an action named "pay" on it
  Then the request is refused with 400 unknown_surface_action and no turn opens

@verify=site-action-malformed
Scenario: a malformed action is a refusal
  Given an action whose context serialises above 4096 bytes
  When the visitor posts it
  Then the request is refused with 400 a2ui_action_malformed

@verify=site-action-foreign-surface
Scenario: another conversation's surface cannot be acted on
  Given conversation A received surface "card"
  When conversation B posts an action on "card"
  Then the request is refused with 400 unknown_surface_action
```

### A3 — AG-UI over the same turn pipeline

```gherkin
@verify=site-agui-run
Scenario: one AG-UI run emits the AG-UI lifecycle
  Given a session token for thread T and a stored surface for conversation T
  When the client posts the AG-UI run body {threadId: T, messages: [{role, text}]}
  Then the SSE data frames carry RUN_STARTED, STATE_SNAPSHOT, ACTIVITY_SNAPSHOT per replayed surface, TEXT_MESSAGE_* and RUN_FINISHED last

@verify=site-agui-thread-mismatch
Scenario: a run for another thread is refused
  Given a session token for thread T
  When the client posts threadId U
  Then the request is refused with 400 thread_mismatch

@verify=site-agui-cors-preflight
Scenario: a browser client may preflight the AG-UI route
  Given an allowed Origin
  When the browser sends OPTIONS /api/webchat/conversations/{id}/agui
  Then it answers 204 with the Origin in Access-Control-Allow-Origin and authorization in the allowed headers

@verify=site-agui-token-encoded
Scenario: a percent-encoded conversation token names the same conversation
  Given a conversation token whose binding id follows `~`
  When the client sends it as `%7E`
  Then the run proceeds and streams RUN_FINISHED
```

### A5 — the producer: `surface.show` and the per-job template registry

```gherkin
@verify=surface-template-refused-catalog
Scenario: a component outside the Basic Catalog is refused at authoring
  Given a createSurface template whose component is "Chart"
  When a job designer saves it to /api/jobs/{job}/surface-templates/{key}
  Then the write is refused 422 invalid_surface_template and no row is written

@verify=surface-template-refused-graph
Scenario: a dangling child reference is refused
  Given a template whose Column names child "cta" that no component declares
  When the designer saves it
  Then the write is refused, naming the dangling reference

@verify=surface-show-offered
Scenario: the assistant is offered the job's templates
  Given a job design with template "licence_estimate" (slots seats integer required, plan enum)
  When the assistant's tools are offered for its activity
  Then surface.show is offered and its template input names licence_estimate and its slots

@verify=surface-show-emitted
Scenario: the model shows a declared template and the visitor's stream carries it
  Given a web-chat conversation of that job
  When the assistant calls surface.show {template: "licence_estimate", params: {seats: 40}}
  Then one kind:"surface" frame is published on the conversation stream
  And it carries one createSurface envelope whose catalogId is the Basic Catalog and whose dataModel is {seats: 40}

@verify=surface-show-persisted
Scenario: a shown surface survives a reconnect
  Given the surface above was shown
  Then conversation_surface holds its base envelope (stored before the frame was published)

@verify=surface-show-unknown-template
Scenario: an undeclared template key is refused, never rendered
  Given no template "pricing_grid" exists for the job
  When the model calls surface.show for it
  Then the outcome is unknown_template and no frame and no row exist

@verify=surface-show-invalid-params
Scenario: a slot value outside its declared type or set is refused
  Given licence_estimate declares seats: integer 1..2000 and plan: enum[basic, pro]
  When the call passes "many", 5000, an undeclared key, or misses seats
  Then the outcome is invalid_input and no frame is published

@verify=surface-show-unsupported-channel
Scenario: a conversation that is not a web chat is refused
  Given a conversation whose customer channel is telegram
  When surface.show is called on it
  Then the outcome is unsupported_channel and nothing is published
```

Templates use the `rule_slot` precedent, not a new table: `job_overlay_row` object `surface_template` (migration
0271), so Draft/Live and tenant isolation come from the existing design ledger. Stored per-conversation surface
state is `conversation_surface` (migration 0270), one row per (conversation, surface) holding the cumulative
envelopes base first. The Basic Catalog is vendored at
upstream `a2ui` `f30d0c1b` (`crates/agent-api/assets/a2ui/PROVENANCE.md`). Entitlement is unchanged: `surface.show`
is a `W` built-in and `DesignToolsets` must grant it — the deployed website job needs that grant in its platform
template layer, which is a data step, not this repo's code.

### A4 — streaming voice with barge-in (separate lane; not this commit)

```gherkin
@verify=site-voice-bargein
Scenario: speaking over playback cancels it
  Given a streamed answer playing
  When the client sends a barge-in frame
  Then the TTS stream ends within 300 ms and the reply is truncated at the turn pipeline
```

## Definition of ready (INVEST)

- **Independent** — A1/A2/A3 touch `interaction/a2ui.rs` (new), `channels/{core,connector,webchat}.rs`,
  `conversations/webchat_stream.rs` and one migration; no other lane's files.
- **Negotiable** — the outcomes above are fixed; the envelope plumbing details are settled at delivery.
- **Valuable** — removes the measured gap: the public stream cannot replay, carries no surface, accepts no action.
- **Estimable** — baseline measured; the binding/origin/rate-limit machinery exists and is reused.
- **Small** — one branch, one PR; A4 is a separate unit.
- **Testable** — six `@verify` scenarios with named tests.

## Definition of done

Evidence as of 2026-12-13, re-checked against origin/main 2026-12-17. A row is done only with the command and its result; the DB rows run under the test
harness's throwaway PostgreSQL 19 (`~/.claude/scripts/cargo-guard.py cargo test -p agent-api --test all <module>`,
interactive on m4 — the lane's gate is the PR's CI, never this loop).

| Scenario | Evidence | Verify |
|---|---|---|
| `@verify=site-stream-replay` | the edge forwards `Last-Event-ID`; core replays the stored staff deliveries after a `msg/<id>` cursor (or the newest deliveries when the last frame was a surface, which the page dedupes) | `channel_internal::web_presence_stream_replays_after_the_cursor` |
| `@verify=site-surface-frame` | frame shape unit-tested (`webchat_stream::surface_frame`); the edge replays stored surfaces on connect | `b4::events` (frame plumbing), edge replay covered by the stream test |
| `@verify=site-action-accepted` | route test: an action-only click opens the turn and the stored customer text is `A2UI user action:\n{…"seats":40}` | `channel_internal::web_presence_action_carries_its_context` |
| `@verify=site-action-refused` | route test: an undeclared event is 400 `unknown_surface_action` | `channel_internal::web_presence_action_undeclared_is_refused` |
| `@verify=site-action-malformed` | route test: a context over 4096 bytes is 400 `a2ui_action_malformed` | `channel_internal::web_presence_action_oversized_is_refused` |
| `@verify=site-action-foreign-surface` | route test: another conversation's surface is 400 `unknown_surface_action` | `channel_internal::web_presence_action_foreign_surface` |
| `@verify=site-agui-run` | `POST /api/webchat/conversations/{id}/agui` runs the same turn and streams `RUN_STARTED`, `STATE_SNAPSHOT`, one `ACTIVITY_SNAPSHOT` per stored surface, the answer's `TEXT_MESSAGE_*`, `RUN_FINISHED` last | `channel_internal::web_presence_agui_run_lifecycle` |
| `@verify=site-agui-thread-mismatch` | a `threadId` other than this conversation is 400 `thread_mismatch` before a turn opens | `channel_internal::web_presence_agui_thread_mismatch` |
| `@verify=site-agui-cors-preflight` | OPTIONS on the AG-UI route answers 204 with ACAO + allowed headers (found by the U5 browser harness, whose `Authorization`+JSON POST failed the preflight with 405) | `channel_internal::web_presence_agui_cors_preflight_and_encoded_token` |
| `@verify=site-agui-token-encoded` | `raw_param` percent-decodes the query value; `~` as `%7E` still verifies and runs (found by the U5 harness URL re-encode) | same test; unit `raw_param_accepts_percent_encoded_values` |
| `@verify=surface-template-refused-catalog` | `interaction::surface_template::tests::a_component_outside_the_catalog_is_refused` | unit, green |
| `@verify=surface-template-refused-graph` | `interaction::surface_template::tests::a_dangling_child_is_refused` (+ cycle/orphan/root) | unit, green |
| `@verify=surface-show-offered` | `b4::surface_show::the_tool_offer_names_the_jobs_templates` | unit, green |
| `@verify=surface-show-emitted` | `b4::surface_show::a_shown_surface_is_stored_and_published` | DB, green 2026-12-12 |
| `@verify=surface-show-persisted` | same test (the row is asserted before the frame) | DB, green 2026-12-12 |
| `@verify=surface-show-unknown-template` | `b4::surface_show::an_undeclared_template_is_refused_and_publishes_nothing` | DB, green 2026-12-12 |
| `@verify=surface-show-invalid-params` | `b4::surface_show::params_outside_the_schema_are_refused` | DB, green 2026-12-12 |
| `@verify=surface-show-unsupported-channel` | `b4::surface_show::a_conversation_that_is_not_a_web_chat_is_refused` | DB, green 2026-12-12 |

Run of 2026-12-12 (m4): `cargo test -p agent-api --lib surface_template` → 18 passed; `cargo test -p agent-api
--test all b4::surface_show` → 4 passed, 1 failed on the first parallel run with `PoolTimedOut` in the harness's
shared test-Postgres bootstrap (`tests/common/mod.rs:422`, before the test body); that test passed alone on rerun.
On this host the harness's own Redis container bootstrap fails, so the run needs `REDIS_URL` pointing at a redis
container (CI exports one). The lane's real gate is the PR's CI; this loop is a development aid.

Run of 2026-12-13 (m4, `REDIS_URL` at a fresh local container): the route tests live in the edge module of the
consolidated `--test all` binary (`channel_internal.rs` owns the real-core `CoreLink` harness; `tests/b4` has no
edge). `channel_internal::web_presence_stream_replays_after_the_cursor` → 1 passed;
`web_presence_action_carries_its_context`, `web_presence_action_undeclared_is_refused`,
`web_presence_action_oversized_is_refused`, `web_presence_action_foreign_surface` → each 1 passed.
The AG-UI adapter (A3) is `interaction/agui.rs` (3 unit tests) plus the route tests in
`channel_internal::web_presence*`. As of origin/main 2026-12-17 there are eight such route tests (stream replay, four
action cases, AG-UI run lifecycle, thread mismatch, and one CORS-preflight + percent-encoded-token test covering
both scenarios). The 2026-12-13 run recorded **7 passed** in one invocation; the separate `interaction::agui` unit
tests cover the pure lifecycle. A multi-invocation
run hit the harness's own `PoolTimedOut` at bootstrap (`tests/common/mod.rs:422`, before any test body, under this
box's container/compile load); every affected test passed on the consolidated rerun — the same flake the 12-12 run
recorded.
Writing these found two defects, both fixed: the action was looked up under the widget's conversation id instead of
agent-api's (every action would have refused `unknown_surface_action`), and an action-only click was refused as
`invalid_messages` before the action was read.

## Out of scope

- The `websites` app and the conveyor authoring path (other repos).
- Poppy, TAP, UCP and the funnels (Wave 2/3).
- Streaming voice (A4, its own lane).

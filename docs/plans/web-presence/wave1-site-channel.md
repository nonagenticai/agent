# Wave 1 — the public site channel and A2UI surfaces (agent)

Delivery item for `nonagenticai/agent`, lane `lane/web-presence`. Owner plan:
`~/.claude/plans/claude-plans-do-a-critical-review-stage-composed-locket.md` (Wave 1). Inventory that
sizes it: `conveyor docs/plans/web-presence/site-parity-inventory.md` (#2383).

## What exists today (measured against origin/main, 2026-12-12)

| part | state | evidence |
|---|---|---|
| public session route | exists, keyed by widget key → tenant/job | `channels/webchat.rs:783,953-1035`; `bindings.rs:37-50` |
| per-binding origins | exists, `settings.allowed_origins` | `webchat.rs:832-840`; `bindings.rs:47` |
| rate limits | exists: 30 msgs/10 min/IP, 10 visitor ids/hour, 300/min/key, 2 streams/conversation | `webchat.rs:115-123,662-780` |
| public SSE | exists, `message` frames with `kind` | `webchat.rs:795,1865-1917`; `webchat_stream.rs:73-78` |
| SSE replay on the public stream | **absent** — reconnect re-reads history (`?after_ms=`); the generic hub replays 200 but the webchat stream does not | `webchat_stream.rs:14`; `webchat.rs:1965` |
| surface frames | **absent** — kinds are `text\|handover_notice\|csat_request` | `webchat_stream.rs:73`; `webchat.rs:366-376` |
| inbound action | **absent** — free text and attachment ids only | `webchat.rs:1114-1138` |
| A2UI envelope logic | **absent in this repo** | grep: zero hits |
| AG-UI adapter | **absent** | grep: zero hits |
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
  Then a frame of kind "surface" carries the surfaceId and the envelopes, and the text frame carries no markup
```

### A2 — an action is accepted, validated and turned into a typed turn

```gherkin
@verify=site-action-accepted
Scenario: a declared action becomes a turn with typed context
  Given a surface the conversation received with a component declaring event "book_call"
  When the visitor posts {"action": {"surfaceId": "card", "name": "book_call", "context": {"seats": 40}}}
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
Scenario: one RunAgentInput emits the AG-UI lifecycle
  Given a session token for thread T
  When the client posts RunAgentInput {threadId: T, messages: [...] }
  Then the stream carries RUN_STARTED, TEXT_MESSAGE_*, ACTIVITY_SNAPSHOT per replayed surface, RUN_FINISHED

@verify=site-agui-thread-mismatch
Scenario: a run for another thread is refused
  Given a session token for thread T
  When the client posts threadId U
  Then the request is refused with 400 thread_mismatch
```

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

| Scenario | Evidence at completion | Verify: |
|---|---|---|
| `@verify=site-stream-replay` | to fill | `crates/agent-api/tests/site_channel.rs::stream_replays_from_cursor` |
| `@verify=site-surface-frame` | to fill | `crates/agent-api/tests/site_channel.rs::surface_frame` |
| `@verify=site-action-accepted` | to fill | `crates/agent-api/tests/site_action.rs::declared_action_turn` |
| `@verify=site-action-refused` | to fill | `crates/agent-api/tests/site_action.rs::undeclared_action_refused` |
| `@verify=site-action-malformed` | to fill | `crates/agent-api/tests/site_action.rs::malformed_action_refused` |
| `@verify=site-action-foreign-surface` | to fill | `crates/agent-api/tests/site_action.rs::foreign_surface_refused` |
| `@verify=site-agui-run` | to fill | `crates/agent-api/tests/site_agui.rs::run_lifecycle` |
| `@verify=site-agui-thread-mismatch` | to fill | `crates/agent-api/tests/site_agui.rs::thread_mismatch` |

## Out of scope

- The `websites` app and the conveyor authoring path (other repos).
- Poppy, TAP, UCP and the funnels (Wave 2/3).
- Streaming voice (A4, its own lane).

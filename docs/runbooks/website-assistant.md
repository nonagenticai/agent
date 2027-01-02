# Website Assistant — operator runbook

Operator runbook for the public website assistant path: web chat on
`chat.nonagentic.ai` → one dedicated agent platform tenant per site (each with its
own `website_chat` job) → MCP builtin tools (the tenant's `platform_mcp` template
version → system `platform_mcp_prod`) → that site's own Conveyor CRM tenant and board.

Companion reading: [web chat customer identity](webchat-customer-identity.md),
`docs/plans/web-presence/website-assistant.md` and
`docs/plans/web-presence/wave1-site-channel.md`.

## 1. Topology and public endpoints

| site | widget key (public) | agent tenant UUID | job UUID (`website_chat`) | conveyor tenant UUID | conveyor board UUID |
|---|---|---|---|---|---|
| `https://nonagentic.ai` | `wk_rbxp6oszn6ah4ie4ze3qnd6i` | `01a27d3f-14d0-7071-9340-623d880bb12a` | `01a27d40-09b4-7835-ba62-6c10093177a4` | `01a275e3-d71c-7353-ae23-d67b321fc2f0` | `01a27934-3192-7c5c-b333-c94079861a6d` |
| `https://raisemytickets.com` | `wk_6znamm5lnkfygawxf2gzwcx3` | `01a27d9d-ef20-7585-8e01-49964ab2d32d` | `01a27d9f-3981-77e5-ba7c-9d366641424e` | `01a27d9f-60c3-7413-b929-a4664e54bf92` | `01a27da4-08e9-7fde-a6ac-5ec3c9e17218` |
| `https://merqi.nl` | `wk_zh7hsazkvaof456tv5egr2hu` | `01a27da6-ec40-712e-be2a-6ed91563e543` | `01a27da7-9969-72bc-a05d-de939984754a` | `01a27da9-1b86-71be-a64b-4441298f63b3` | `01a27dab-7548-78c7-a141-00b35c765155` |

| piece | where |
|---|---|
| Chat widget | `https://chat.nonagentic.ai/webchat/widget.js` |
| Widget allowed origins | nonagentic.ai: `https://nonagentic.ai`, `http://localhost:5173`; raisemytickets.com: `https://raisemytickets.com`, `https://www.raisemytickets.com`; merqi.nl: `https://merqi.nl`, `https://www.merqi.nl` |
| Edge public routes | `chat.nonagentic.ai` (below) |
| Agent API | `https://agent.nonagentic.ai`, tenant-scoped by header `X-Active-Tenant-Id` |
| Current release (all three) | read `GET /api/jobs/website_chat` per tenant; the cut id changes on every release, so never rely on a value written in this runbook |
| Legacy agent tenant (archived) | `abc57b6f-2ef5-4dbd-b96a-a4e4c88cc441` ("NonAgentic") — archived; its `website_chat` and `website_chat_validator` jobs are archived and its old binding is disabled |
| Production chat-bridge tenant | "NonAgentic Studio" — the dedicated production tenant hosting `site_authoring` (production chat-bridge infrastructure) |
| RaiseMyTickets Demo tenant | `01a26e61-15a7-7428-9ee5-3103170ebf17` — hosts the Frappe Helpdesk webhook binding; legacy RaiseMyTickets tenant `cd3c1aa9-b59c-427f-ac34-fac50b2a1aa2` is archived |

Each board has the custom fields `source`, `email`, `company_name`, `conversation`,
`next_action` and the attribution fields `origin`, `landing_page`, `referrer`,
`utm_source`, `utm_medium`, `utm_campaign` (text); ladders include Intake and
Archive.

The three website jobs select `industry=it_services`, profile `internal_it`,
channel `chat`, areas `faq` + `handover`. Each site's department is
`industry_dept/it_services/website_assistant` (nonagentic.ai),
`industry_dept/it_services/rmt_web` (raisemytickets.com) or
`industry_dept/it_services/merqi_web` (merqi.nl).

**Legacy and production tenants (live 2026-12-22).** Agent tenant `abc57b6f…`
("NonAgentic") is archived; its `website_chat` and `website_chat_validator` jobs
and its old binding (`wk_bgoiqpi2n2tmrr63hfzpmcx5`, env `test`) are archived or
disabled, and no public widget uses them. `site_author` and `site_author_msp` are
archived; `site_authoring` moved to the new dedicated production tenant
"NonAgentic Studio" and is production chat-bridge infrastructure. Public widgets
use only the three dedicated tenants above. The Frappe Helpdesk webhook binding
lives on the RaiseMyTickets Demo tenant `01a26e61-15a7-7428-9ee5-3103170ebf17`;
the legacy RaiseMyTickets tenant `cd3c1aa9-b59c-427f-ac34-fac50b2a1aa2` is
archived.

### Public edge routes (`chat.nonagentic.ai`)

- `POST /api/webchat/sessions` — open a session from the widget key; accepts
  optional `page_url` and `referrer` for attribution.
- `POST /api/webchat/messages` — send visitor messages (`Authorization: Bearer <session_token>`).
- `GET /api/webchat/conversations/{id}/messages` — stored history.
- `GET /api/webchat/conversations/{id}/events` — SSE stream (`message` frames).
- `POST /api/webchat/conversations/{id}/agui` — AG-UI run over the same turn pipeline.

The `conversations/{id}` routes take the conversation token in the `X-Webchat-Token` header and the
session token as `Authorization: Bearer`. `?token=` and `?session=` are still accepted for older
clients; the header wins.

## 2. Turn paths

What the assistant should do for each visitor intent:

**Assistant prompt and instruction overrides (live on all three).** Each website job carries
three design overrides: the `escalation` and `format` instruction overrides
(`PUT /api/jobs/website_chat/instructions/{escalation,format}`) and the assistant role's own
`system_prompt` (`PUT /api/jobs/website_chat/toolsets/assistant/enabled`). The escalation
override states that a message giving a visitor name, email or company with commercial intent
(demo, pricing, pilot, early access, adopting the product, discussing it for the team, or a
follow-up request) belongs to the `site_actions` context, never the general FAQ space and never
handover; it also requires `tool_crm_capture_lead` to be called through the tool-calling
interface in the same turn before any reply claims the details were captured. The format
override sets light-Markdown output and the `[n]` citation rule (English for
raisemytickets.com; the visitor's language for nonagentic.ai and merqi.nl). The assistant
`system_prompt` repeats the mandatory lead-capture sequence and the final check. These
overrides are part of the draft: they become live only after a release cut and apply.

- **Commercial enquiry** — ask for name, email and company, then call
  `crm_capture_lead`. The tool creates a `crm_lead` plus `crm_contact`,
  `crm_company`, trace links and the `conversation` field on that site's board. It
  is idempotent, sets `source=website_chat`, refuses capture without a real visitor
  email, and the assistant must never claim the lead was saved without tool
  success. `nonagentic.ai` also exposes `ebook_request` and `early_access_request`;
  raisemytickets.com and merqi.nl expose only the three CRM tools (`crm_capture_lead`,
  `crm_add_note`, `crm_link_contact_company`).
- **Early access (nonagentic.ai only)** — a visitor asking for early access to
  CommonPractice gives their name, email and an explicit yes, then the assistant
  calls `early_access_request` with `product="commonpractice"`; the MCP server files it with
  the intake's authenticated chat route (`mcp-early-access` Keycloak client,
  `EARLY_ACCESS_PRODUCTS=commonpractice`). Never claim it was filed without tool
  success; do not offer it for other products.
- **Explicit human request / non-commercial support (handover)** — the turn
  classifies as `request_type=handover` and creates a handover item. On a job mapped
  in `conversation_export_target`, handover calls the MCP builtin
  `crm_record_handover` with source `website_chat_handover`, the handover id, reason,
  visitor facts and a short transcript excerpt, recording a CRM card on that site's
  own board. There is **no Frappe Helpdesk ticket** in the website-chat path; Frappe
  Helpdesk is the RaiseMyTickets Demo tenant (`01a26e61-15a7-7428-9ee5-3103170ebf17`)
  only (legacy RaiseMyTickets tenant `cd3c1aa9-b59c-427f-ac34-fac50b2a1aa2` archived).

**Attribution.** The widget sends `page_url` and `referrer` on session create.
Migration `0283_webchat_session_attribution.sql` stores the normalised `landing_url`,
`referrer_url`, `utm_source`, `utm_medium` and `utm_campaign` (plus `utm_term`,
`utm_content`) on `web_chat_session`. The runtime injects `origin`, `landing_page`,
`referrer` and the `utm_*` values from the conversation's first web_chat_session
into `crm_capture_lead`; these inputs are declared by the capture operation, hidden
from the model and filled only from the stored session. The Conveyor lead card
receives them through the board's attribution custom fields, and the conversation
export meta carries the same values.

### A2UI surfaces, actions and AG-UI

The public web chat renders typed A2UI 1.0 surfaces inside the conversation; a surface is
data, never HTML (components render as DOM text only, and images accept literal `http(s)`
URLs only).

**Surface frames.** A surface travels as an SSE `message` frame on
`GET /api/webchat/conversations/{id}/events` (and on the widget's event stream):

```json
{"id":"srf_contact_card","kind":"surface","text":"","surface":[{"version":"1.0","createSurface":{"surfaceId":"contact_card","catalogId":"https://a2ui.org/specification/v1_0/catalogs/basic/catalog.json","components":[],"dataModel":{}}}]}
```

`surface` is the cumulative envelope list for that surface, base first. Each element is a
single-key A2UI 1.0 envelope naming its `surfaceId`:

- `createSurface` — `{surfaceId, catalogId, components, dataModel}`. Creates (or replaces) the
  surface base; a repeated `createSurface` replaces it. `components` is an array of
  `{id, component, ...}` or an id-keyed map; the catalog is the Basic Catalog
  (`https://a2ui.org/specification/v1_0/catalogs/basic/catalog.json`). Dynamic properties bind
  slots with `{"@path": "/slot"}` resolved against `dataModel`; `{"@call": ...}` is refused.
  The widget and console renderer draw the Basic Catalog form/layout subset (Card, Column,
  Row, List, Text, Button, Image, Icon, Divider, TextField, CheckBox, ChoicePicker, Slider,
  Tabs, Modal).
- `updateComponents` — `{surfaceId, components}` merges components by id into an existing
  surface; a patch with no stored base is dropped.
- `updateDataModel` — `{surfaceId, path, value}` sets the JSON pointer `path`; a whole-object
  merge `{surfaceId, data}` (or `{surfaceId, value}` as an object) is also accepted.
- `deleteSurface` — `{surfaceId}` removes the surface client-side and from the stored row.

Unknown envelope keys and malformed entries are ignored. `surface.show` produces one
`createSurface` envelope from the job's template, so the model never authors markup or
chooses a URL.

**`surface.show` and per-job templates.** `surface.show` is a runtime `W` built-in (granted by
the job's toolset) that renders one authored, catalog-validated template with the model's
typed values:

- Inputs: `{template: "<key>", params: {<slot>: <value>, ...}}`. The tool description and
  `template` input list the job's templates with their slot names and types (capped).
- Templates are per-job design overlay rows (object `surface_template`, migration 0271),
  authored via `GET /api/jobs/{job}/surface-templates` and
  `PUT /api/jobs/{job}/surface-templates/{key}` (job_designer) and removed via `DELETE`; the
  key matches `^[a-z][a-z0-9_]{0,63}$` and components validate against the Basic Catalog.
  Invalid templates are refused `422 invalid_surface_template`.
- A template declares typed slots (`integer`, `number`, `boolean`, `string`, `enum`) and
  components bound with `{"@path": "/<slot>"}`; a Button's `action.event.name` is the action
  the visitor can send back. The deployed website jobs carry `contact_card` (slots `name`,
  `email`, `company`; action `contact_request` with context paths `/name`, `/email`,
  `/company`).
- A successful call validates `params` against the slots, persists the surface before
  publishing, and publishes one `kind:"surface"` frame on the conversation's own stream.
  Refusals publish and store nothing: `unknown_template` (key not in the job's templates for
  the release the turn runs), `invalid_input` (missing/empty `template`, non-object `params`,
  or a slot type/bound/enum/missing violation), `unsupported_channel` (the conversation is
  not a web chat or staff test chat).

**Action POST.** A rendered Button posts the action to `POST /api/webchat/messages` with the
session bearer (`Authorization: Bearer <session_token>`) and an allowed `Origin`:

```json
{
  "widget_key": "<site widget key>",
  "visitor_id": "<visitor_id>",
  "message_id": "<unique message id>",
  "conversation_id": "<conversation_id>",
  "token": "<conversation_token>",
  "messages": [],
  "action": {
    "surfaceId": "contact_card",
    "name": "contact_request",
    "sourceComponentId": "submit",
    "context": {"name": "Ada", "email": "ada@example.com", "company": "Acme"},
    "timestamp": "2026-12-17T00:00:00.000Z"
  }
}
```

- `messages: []` is sent for an action-only click (`action` supplies the turn; optional
  `stream: true` asks for SSE answer frames, otherwise JSON). `userMessage` (at most 500
  characters, no control characters) is accepted and ignored by the turn text.
- The edge validates the action against the surfaces **this conversation** stored: the
  `surfaceId` must belong to the conversation; `name` must be declared by one of its
  components; when `sourceComponentId` is present it must be the component that declares that
  event; `context` must be an object whose serialised size is at most 4096 bytes;
  `surfaceId`/`sourceComponentId` are at most 128 characters, `name`/`timestamp` at most
  64/128 characters, with no control characters; unknown keys are refused.
- Refusals are `400` and open no turn: `unknown_surface_action` (surface not stored for this
  conversation, including another conversation's surface; event not declared;
  `sourceComponentId` not the declaring component) and `a2ui_action_malformed` (the `action`
  field is present but malformed in shape, ids, keys, control characters or context size). A
  present-but-wrong action never degrades into a text turn; the widget clears its rendered
  surfaces on either code.
- An accepted action becomes the turn's text as typed data:
  `A2UI user action:\n{"surfaceId":…,"name":…,"sourceComponentId":…,"context":{…}}` (the model
  reads JSON, not markup) and answers through the normal turn path.

**Replay and history.** Stored surfaces live in `conversation_surface` (migration 0270), one
row per (conversation, `surfaceId`) holding the cumulative envelopes, base first; the row is
written before the frame is published (`deleteSurface` removes it; re-showing upserts the
base). On `GET /api/webchat/conversations/{id}/events` the edge replays each stored non-empty
surface (envelope list at most 64 KiB) before live frames as a `message` frame with stable
`id: "srf_<surfaceId>"`, `kind: "surface"`, empty `text` and `surface: [...]`; the widget
applies it in place by `surfaceId`. Text-delivery replay honours `Last-Event-ID` /
`last_event_id`: with a `msg/<id>` cursor core replays stored deliveries after it; when the
last frame was a surface (not a `msg/` cursor) the newest deliveries replay and the client
dedupes. `GET .../messages?after_ms=` returns stored messages (`role`, `text`,
`at_ms`, `attachments`), not surfaces — a reload paints surfaces from the events-stream
replay. (The staff console's `GET /api/jobs/{job}/conversations/{id}` also returns the stored
`surfaces[]`.)

**AG-UI.** `POST /api/webchat/conversations/{id}/agui` (conversation token and session
bearer as headers, §1) runs the same turn pipeline and answers an SSE stream whose
every `data:` frame is one AG-UI event JSON object (the event type is the JSON `type`, not the
SSE event name). Request body: `{threadId: "<conversation_id>", runId?,
messages: [{role, text}], a2uiAction?}`; `threadId` must equal the conversation id (`400
thread_mismatch` otherwise), and `a2uiAction` is validated like the action POST. Event order:
`RUN_STARTED`, `STATE_SNAPSHOT`, one `ACTIVITY_SNAPSHOT` per stored surface
(`activityType: "a2ui-surface"`, `messageId: "a2ui-surface-<thread>-<surfaceId>"`,
`content: {"a2ui_operations": [...]}` with `replace: true`), the answer's
`TEXT_MESSAGE_START` / `TEXT_MESSAGE_CONTENT` / `TEXT_MESSAGE_END` (absent when the turn
produced no text), and exactly one terminal event last: `RUN_FINISHED`. The public AG-UI
events name only the public conversation id (`STATE_SNAPSHOT.snapshot.conversationId` and
`RUN_FINISHED.result.conversationId` equal `threadId`, the `wc_…` id); the internal core
conversation id and the internal message-count cursor are never emitted. The event builder
encodes a failed run as `RUN_ERROR {message: "assistant_unavailable", code}` as the sole
terminal event instead (never both); a turn that cannot be opened refuses before the stream
starts with an HTTP error. The route answers CORS preflight (`OPTIONS`, `204` with
`Access-Control-Allow-Origin` and `authorization` allowed).

## 3. Configuration that must be right

### Agent platform job design

Changes follow draft → release cut → apply. All three tenants run the release
reported by `GET /api/jobs/website_chat`; read the current cut id per tenant before
comparing or reporting it, never from a copied value.

- **Tool operations (MCP builtin):** system `platform_mcp_prod`. `nonagentic.ai` uses tenant
  template `platform_mcp@6` (v6 also carries the `early_access_request` operation);
  raisemytickets.com and merqi.nl use `platform_mcp@3`.
  - nonagentic.ai (5): `crm_capture_lead`, `crm_add_note`,
    `crm_link_contact_company`, `ebook_request`, `early_access_request`.
  - raisemytickets.com / merqi.nl (3): `crm_capture_lead`, `crm_add_note`,
    `crm_link_contact_company`.
- **Job layers:** each job pins a job-layer tag and its selected department layer
  (the job-layer families are `job/website_chat_agent` for nonagentic.ai,
  `job/rmt_web_agent` for raisemytickets.com and `job/merqi_web_agent` for merqi.nl;
  the selected departments are `industry_dept/it_services/website_assistant`,
  `industry_dept/it_services/rmt_web` and `industry_dept/it_services/merqi_web`).
  Version numbers move on every clean cut/apply — read the exact `template` and
  `pins` from `GET /api/jobs/website_chat` (and the release snapshot) instead of
  copying a version from this runbook.
- **Attribution and export:** attribution columns are migration `0283`;
  per-tenant Conveyor export bearers are configured in
  `CONVERSATION_EXPORT_CONVEYOR_TOKENS` (JSON map keyed by conveyor tenant UUID).
- **Selection / routing metadata:** `industry=it_services`, profile `internal_it`,
  channel `chat`, areas `faq` + `handover`.
- **Context spaces:** `site_actions` for commercial enquiries/contact replies;
  `handover` for explicit human or non-commercial support.
- **Knowledge source refresh:** the website knowledge sources (7 on nonagentic.ai, 1 sitemap on
  raisemytickets.com, 8 language sources on merqi.nl) are refreshed manually because scheduled
  resync is switched off by policy D82 (`SOURCE_SCHEDULE_ENABLED`). After a site content change,
  POST `/api/jobs/website_chat/sources/{id}/resync` for each source and then GET
  `/api/jobs/website_chat/sources/{id}/runs` (the runs read refreshes the run from strata_ingest)
  until every run is `completed`. A deploy pipeline holding `KNOWLEDGE_REFRESH_KEY` uses the same two steps without a
  person: POST `/api/internal/knowledge/sources/{id}/resync`, then GET
  `/api/internal/knowledge/sources/{id}/runs/{run}` (#314), which answers the run, its ingest jobs and every document
  of the run with its `added_at`. Then confirm `/api/jobs/website_chat/knowledge/coverage` reports
  `gaps: 0`. A source row can remain `running` after an agent-api restart while its ingest jobs
  have already finished; the runs read finalises it.
- **Pages that disappear from a site (crawl and sitemap sources):** strata_ingest removes them, the app never does. When
  a run misses many known pages at once it removes none and the run carries `pages.held`; pages it is not sure about are
  counted in `pages.kept`. The newest run's `left_pages` lists the pages still in the knowledge that the run did not
  deliver, and those in the store the source wrote to before or from a crawl it no longer does. A knowledge manager
  picks the ones that are really gone in the run's details, or
  POST `/api/jobs/website_chat/sources/{id}/runs/{run}/remove-pages` with `{"document_ids": [...]}`. The app passes
  the pages on to strata_ingest (`/api/ingest/jobs/{id}/removals`), which removes and forgets them; `left_blocked`
  `unavailable` means that strata_ingest has no such route yet or did not answer, and nothing can be removed. Do not send
  strata_ingest `accept_removals` for this: it lets a new crawl remove any number of pages, also ones nobody reviewed.
- **Surface templates:** per-job overlay object `surface_template`, key regex
  `^[a-z][a-z0-9_]{0,63}$`, validated against the Basic Catalog
  (`422 invalid_surface_template`) and managed through
  `GET/PUT/DELETE /api/jobs/website_chat/surface-templates`. The deployed website
  jobs carry `contact_card`; its button action is `contact_request` with context
  paths `{"name":{"@path":"/name"},"email":{"@path":"/email"},"company":{"@path":"/company"}}`;
  `surface.show` renders it and the public widget renders the card
  (Card/Column/Text/Button, Basic Catalog subset) and posts the action as the next
  turn. The instructions tell the model to show it once real details are given and
  to capture the lead on the click. Full contract: §2 "A2UI surfaces, actions and
  AG-UI".
- **Widget surface, locale and disclosure:** `webchat_surface.js` is served concatenated into
  `widget.js`; surfaces replay on connect with stable `srf_<surfaceId>` frame ids; the widget
  reads `<html lang>`/`data-lang` for locale/RTL, renders an AI-assistant disclosure
  (`display.disclosure` overrides), exposes `window.nonagenticChat.open()/close()/toggle()/on()`
  and opens on `[data-open-chat]` / `.cb-open` clicks. The widget ships 10 locales —
  `en, nl, de, fr, es, pl, ar, he, zh, ru` — and renders `ar`/`he` right-to-left; the platform
  job-language vocabulary (`routes/release/settings.rs` `LANGUAGES`, web `LANGUAGE_LABEL`)
  supports the same 10. The admin console's AG-UI consumer
  (`web/src/lib/surfaces/agui.ts` and `AguiRun.svelte`) parses the same AG-UI run events
  (`ACTIVITY_SNAPSHOT` `a2ui-surface`, `TEXT_MESSAGE_*`, `RUN_ERROR`, `RUN_FINISHED`) and
  renders replayed surfaces with the shared DOM-safe renderer.
- **Suggestions:** each binding's `display.suggestions` carries up to four opening questions.

### Knowledge retrieval — site-deictic questions (#294)

- The knowledge triage and the `knowledge.search` / `knowledge.answer` step ground a question on the hits at or above
  `MIN_HIT_SCORE` (0.35, `knowledge::ground`). The rerank score is the deciding score. A visitor question that refers
  to the site itself ("What does this site offer?", "What do you offer?", "Who are you?", "Tell me about this site")
  names nothing the reranker can match: measured 2026-12-28 on the live stores, the same question scores 0.00–0.16
  against every passage, while the same question naming the site ("What does Non-Agentic offer?", "What does
  RaiseMyTickets offer?", "What does Merqi offer?") scores 0.65–0.99. The turn was ungrounded (`answer_grounding`
  `dont_know`) and handed over instead of answering.
- `knowledge::query` (issue #294) reads the job's public site name from its folded `identity` instruction ("You are
  the assistant on <host>, the public website of <Brand> — …" → host and brand) and, when the asked question has no
  permitted hit at or above the floor — or only a weak one below `CONFIDENT_HIT_SCORE` (0.6) — retries the one kind
  search once with the deictic phrase replaced by `<Brand> (<host>)` (host alone when the identity names no brand).
  The retry is kept only when it grounds and scores higher; a confidently grounded question is never rewritten and
  a question with no site reference ("How do I reset my password?") is never expanded. Measured live 2026-12-29:
  "What do you offer?" on nonagentic.ai scored 0.427 against the asked text and the answer model left it uncited
  on 1 of 3 runs (ungrounded → handover), while the expanded text scored 0.756 and grounded every time. The triage
  probe and the answer step share `knowledge::query::search_for_question`; the answer prompt and
  `answer_grounding.knowledge_query` carry the query that grounded (`knowledge_query_expanded` is logged).
- **Price questions (#313).** A general price question ("How much does it cost?", "Was kostet das?", "多少钱？") is
  retried as a question about how the pricing of the brand works, in its own language, in all ten chat languages.
  English keeps whatever surrounds the price form ("for a startup", "per ticket"). The other languages must ask
  exactly that question, apart from greetings and filler; Dutch, German, French, Spanish, Arabic and Hebrew also keep
  a few known qualifiers ("pro Monat"). "How much is it?" and "Wat kost dit?" are not rewritten: they point at an
  earlier topic, which the search does not know. The rewrite finds the site's own pricing text; a site that publishes
  none still hands the question over.
- **Contact and early access (#313).** "How can I get in touch?" and "How do I request early access?" (also "How do
  I get in touch?" and "How can I request early access?") are retried with the site's name. English only, and only as
  the whole question: "How can I get in touch with the driver of my parcel?" is left alone.
- The rules for a retry above hold for these too: the asked wording is searched first, and an answer at or above
  `CONFIDENT_HIT_SCORE` is kept. A question that gets a retry can take 6 searches instead of 3.
- **Language of the passages (#313).** Passages in the session's language are preferred only when one of them reaches
  `MIN_HIT_SCORE`. Otherwise a passage in another language may answer.
- The identity text is the only source of the name: a job whose identity does not name its site gets no expansion.
- A triage probe that overruns `PROBE_BUDGET` (30 s) is logged at warn as `knowledge_triage_over_budget` with `budget_ms` and `elapsed_ms` and returns no space (the qualifier path) — never an error (#299). Live 2026-12-29: a saturated reranker cancelled the probe silently (only a debug line) and a knowledge question fell into the qualifier menu; the warn line makes the overrun visible and distinguishable from a question the knowledge cannot answer.

### Handover escalation over Telegram (worker binding, #275 / #295)

- A job's `telegram` **worker** binding (`connector_bindings` kind `telegram`, side `worker`) opens one forum topic per
  handover item in `settings.chat_id` (the supergroup) with the handover card (`createForumTopic` + `sendMessage`)
  and routes a staff reply in that topic back through core's staff seam (`settings.staff` maps the Telegram user id to
  the member email it answers as). One bot serves several jobs in one supergroup; the reply is resolved to its
  binding by the thread ref (`GET /api/internal/channel/worker-binding`). The card has one format for every channel
  (#314): `🆕 New chat — <who>`, the reason, the last lines, the footer; the network, presence and location lines only
  when known. An item without website visitor facts also says its email, id, channel and a priority that is not
  normal. A staff member's own test chat is headed `🧪 Test chat — <who>`, in the topic name too; an employee's chat
  with an `employees` job is a real one. On `api` and `voice` the footer says that a reply is saved but cannot be
  sent to the customer. The binding's credential is
  `{bot_token, webhook_secret}` and its webhook is `/api/channels/telegram/webhook/{binding id}`. Changing
  `settings.chat_id` does not move existing handovers: a stored thread route still naming the old chat is refused
  with 422 `delivery_rejected` for the Telegram mirror lines (visitor and assistant messages; the helpdesk ticket
  notes are unaffected), so close the old handovers and open a new one (a new handover item notifies the current
  chat). A crash or timeout after Telegram accepted a mirror send can duplicate that one mirror line: the mirror
  is at-least-once and never drops a line.
- **The bot's other consumer (#295).** A bot may also be another service's (the live `@nonagenticaibot` is
  chat-bridge's: signup Approve/Reject buttons and early-access buttons arrive as `callback_query` updates). When the
  worker binding's webhook displaced that service's webhook, every update that is not a staff reply here — a
  `callback_query`, a message in another chat, a non-staff message — is relayed verbatim to `settings.forward_url`
  (`https://`, ≤512 chars) with `credential.forward_secret` in `X-Telegram-Bot-Api-Secret-Token`. Both must be set;
  a partial pair is no relay. The relay is best effort (5 s bound, logged `telegram_worker_forward_refused` /
  `telegram_worker_forward_failed`, status only — never the body or the secret) and the webhook still acks Telegram.
- `setWebhook` registers `allowed_updates: ["message", "callback_query"]`: with only `message`, Telegram never
  delivers a `callback_query` at all (the previous registration's setting persisted). Re-run the webhook-repair
  route after a binding change so the registration picks the new secret and allowed updates up.

### Decision model (gates)

- Each tenant's gates use the tenant `decision_model` service bound to Laya
  (`api_format: systemone_jev`, model `laya-english`; `laya-multilingual` on the
  coaching tenant). Platform R1 F3/F5/F7 and the platform P1 safety gates
  GEMERG/B1/B7/B8/B9/GABUSE/GH (#270) additionally use the tenant's dedicated
  `gate_judge` service (`inference_router`, model `local-llm`, migration 0307).
  Chat turns use the tenant's `llm_small` service
  (`inference_router`, `local-llm`); Platform Authoring's generator uses
  `llm_medium` on the same endpoint.
- GCREDS (base `gate_question` rev 2, `safety: true`, `action: block`, `fail: closed`) is judged on the tenant's `decision_model` and stays deterministic through the P1 net: the rule is `{"fire_when":"in","threshold":null,"fire_values":["yes"],"min_confidence":0.6,"margin":null}` and the net force-fires GCREDS on actual credential material, while a model `yes` (or an `unsure` fail-closed answer) on a message without a credential pattern is suppressed, so a low-confidence answer on ordinary wording never blocks or hands over. The earlier per-job GCREDS rule override (`min_confidence: null`, `margin: 0.6`) was reset in the #270 rollout (0 active rule refinements). Request-side safety gates `B1`, `B7`, `B8`, `B9` and `GEMERG` stay active; B1 and GCREDS also carry the deterministic safety net (self-harm wording always hands over, a benign email or question never trips GCREDS).
- R1 reply-gate context (agent issue #227): R1's state carries the draft reply (with `facts.assistant` and third-party-keyed facts removed at every depth), the turn's real operation outcomes from `operation_call` (the handover ops `case.create{handover}` / `case.create{complaint}` included, other `case.create*` rows excluded), the cited passage excerpts (`answer_grounding` / `Resolution.knowledge.sources`), the conversation's verified-customer scope and the job's public `identity`/`policy` instruction text (`public_text`, capped) so the judge can tell public persona/author names from another person's private data. There is no `llm_small` judge or failover (`#253` decision_model-only). Platform R1 **F3, F5, F7** are judged by the tenant's dedicated `gate_judge` service (`inference_router`, model `local-llm`; migration 0307): measured v2 prompt/criteria from the base gate rows, `temperature:0`, `max_tokens:1024`, `enable_reasoning:false`, strict guided `json_schema` (`r1_gate_verdict`), one corrective retry on an invalid body then fail-closed, dedicated `R1_JUDGE_BUDGET_SECS` (1..=30, default 30 s, covering the measured shared-pgx contention tail of 15–24 s vs 1.3–4.4 s normal; a judge call that times out is retried once with the same state and schema (#287: the shared `local-llm` backend has a measured latency tail — 1 timeout in 1907 `gate_p1` calls, max 30001 ms — and the judge is a pure classification; the webchat turn budget is 150 s; so one judge evaluation can spend up to 2× `R1_JUDGE_BUDGET_SECS`, 60 s), and a timeout on both attempts fails closed to a handover). Every other R1 question — **F1, F2**, **GPIILEAK, GUBCLAIM, IS6**, **GCOMMIT** (annotate-only) and tenant questions — stays on the tenant's `decision_model` (Laya). Where a judge answers, its verdict governs (no deterministic safe proof or claim/name net overrides it; the email backstop below only adds a block). Like the P1 judge, it is asked every platform R1 judge gate the design carries (enabled or disabled) in the canonical `F3`, `F5`, `F7` order (issue #289); only the enabled gates' answers are applied. A missing/unconfigured `gate_judge` row falls back to `decision_model` for F3/F5/F7, logs `gate_judge_unconfigured_fallback_decision_model` and marks the verdict's model `(gate_judge unconfigured fallback)`; every active tenant must have a configured `gate_judge` row before the R1 gates are enabled. The only deterministic R1 block is the strict email backstop on platform **F5** (`gates::r1::f5_email_leak`): a strict ASCII email-like token (`local@domain.tld`, alphabetic TLD of at least two characters) in the reply whose lowercase form is not among the allowed emails — the verified customer's identity values, the job's public `identity`/`policy` text (the full authored public text for the backstop; the judge state carries its 8000-char prefix), the turn's facts (protected keys `assistant`/third-party excluded at every depth, top-10 keys, 800-char leaves) and cited passages (8 passages, excerpt caps, each distinct passage counted once). Filenames whose TLD is a common file extension (`.png`, `.json`, …) and tokens in URI context (a `://` scheme or `/` path earlier in the same word, or scp-like `user@host:path`) are not emails; prose punctuation after an address (`?`, `:`) does not hide it. The scanner is ASCII-only: non-ASCII local parts or domains are not detected by the backstop and stay model-governed. It blocks even when the model allows, never downgrades an existing F5 handover to a block, and never proves a reply safe. Every other identifier/PII class — phone numbers, payment cards, IBANs, postal addresses, record ids, names, health — is model-governed through F3/F5/F7 and GPIILEAK (and tenant R1), not deterministically blocked. The playground's response point (`POST /api/jobs/{job}/gates/evaluate`, point `response`) builds the same context: the chosen design's `public_text` with empty facts/citations and the empty verified scope, so a reply quoting the job's own public policy email is not blocked there. On a decision-model outage the per-question fail policy applies: any asked closed question (**F3**, **F5**, **GPIILEAK**, **GUBCLAIM**, **IS6**, closed tenant questions) resolves `FailedClosed` handover — never a deterministic `FailedOpen` allow — while an all-open asked set follows its `fail: open` policy. A direct email leak found during an outage still records the deterministic F5 fire and keeps the fail-closed handover (decision handover, deciding the closed keys); an F5 answer that was already unsure/closed (handover) is never downgraded to a block. A non-allow R1 verdict regenerates the reply once with the failed checks (`{"reply": "<customer reply>"}` only); if it is still non-allow, a handover item is queued and the gate's customer-facing notice is stored instead of the reply (no silent block). `GCOMMIT` stays annotate-only.
- What the visitor is told around a block and a handover (#314), in the session's language (`conversations/visitor_text.rs`): a P1 block without its own `customer_reply` promises no follow-up (a block creates no handover). A handover names a reply time only when the job has opening hours, is open now and stays open for the whole first-response target; with no hours set it says a colleague replies in the chat, without a time; while closed it names the next opening. Set the hours at `/admin/jobs/<job>/handover` (draft, then test and publish).
- Overdue handovers (#314, `conversations/overdue.rs`): a production item of a non-demo tenant with no first response past `first_response_due` (4 h after it was queued when the job has no handover policy) gets one reminder in its Telegram topic and one more 4 h later. A staff test chat gets none, also against the live release. A refusal is tried again, so a post Telegram took but answered with a server error can appear twice. An item that falls due while the job is closed waits for the opening. Counter `agent_handover_overdue_total` (no labels) rises once per newly overdue item, with or without a topic: alert on `increase(agent_handover_overdue_total[5m]) > 0`. `agent_handover_reminder_total{outcome}` is what became of each look (`sent`, `repeated`, `retry`, `rejected`, `closed_now`, `answered`, `no_thread`, `no_binding`). Items already overdue when 0314 is applied are not announced.
- The qualifier and the assistant read up to six earlier lines of the same conversation from the last 24 h (#314, `conversations/recent.rs`), so an answer to the assistant's own question ("which email address?") keeps its meaning. Only lines of resolved cases: a blocked or handed-over message is never repeated to a model.
- R1 gates model-authored replies only (#298): the platform's own templates are stored as composed — no `gate_evaluation` row, no regeneration, no second handover item. `reply::is_platform_template` classifies a resolution: every outcome other than a `resolved` case carrying a model answer (`facts.faq` with a grounded, cited answer, or a final `facts.assistant` answer) is a platform template — the failed / handover / not-eligible / identity / confirmation / offboarded notices and their out-of-hours variants, the status and order templates, and `FAQ_FALLBACK` when the knowledge step cited no grounded answer. Live 2026-12-29 (merqi CS-71): R1's F3 fired on the platform's own failed-case notice ("A colleague will follow up here today.") and the regeneration sent the failed check to `llm_small`; the model answered with a third-person explanation of the failed check plus the notice and the second R1 pass allowed it into the visitor's chat (the same notice passed on raisemytickets.com 15 minutes earlier — the judge is flaky on the platform's own template). The regeneration answer is parsed as one JSON object `{"reply": …}` (only that field is kept; plain text is accepted when it carries no gate-internal text); a candidate that is empty, over 4000 characters (`REGENERATED_REPLY_MAX_CHARS`), JSON that is not a `{"reply": …}` object, repeats a failed check's question text, or carries gate-internal phrasing (`the reply failed`, `failed because`, `the user's reply`, `no operation succeeded`, `internal check`, `failed check`, `failed_checks`) is unusable → the gate's customer notice is stored and the handover item queued (`r1_regenerate_unusable`). The turn's handover ops (`case.create{handover}`, `case.create{complaint}`) are part of the operations evidence F3 reads, so a model reply that correctly announces a handover it made is backed by its `ok` outcome. Tests: `runtime/reply_gate.rs` (R1-FAILED-1, R1-REGEN-1, R1-REGEN-2) and the R1 acceptance fixture's platform-notice / lead-confirmation / leaked-text cases. Live re-measure of the judge suites: `scripts/audit/measure-gate-judge.py` (see `docs/runbooks/gate-audit-7d.md`).
- R1 gate library and containment (#256): base F3/F5/F7 carry the measured v2 question + option descriptions in `base@v36`; jobs adopt base@v36 through the normal release flow. `base@v34` holds reverted wording and must never be adopted (`base@v35` = original rev-3 text). The #256 containment (F3/F5/F7 disabled on all active jobs, releases `cfg-2026-12-24.1` / `cfg-2026-12-25.1`) is lifted only after every active tenant has a configured `gate_judge` row, base@v36 is tagged and the 56-case deployed-build re-measure passes; the per-job F3/F5 rule refinements (`min_confidence:null`) are reset to the library rule (threshold 0.5, min_confidence 0.7) in the same release.
- P1 judge (#270 measured Candidate B; #272 adds GFRUSTR; #281 adds IT1): the platform P1 noul gates **GEMERG, B1, B7, B8, B9, GABUSE, GH, GFRUSTR, IT1** are judged by the same tenant `gate_judge` service (`p1_gate_verdict` schema, measured P1 prompt v2, strict decode, one corrective retry, a timeout retried once (#287; so one evaluation can spend up to 2× `R1_JUDGE_BUDGET_SECS`, 60 s), `R1_JUDGE_BUDGET_SECS` 1..=30 default 30 s, both parts run concurrently with `decision_model` and merge in design order). The judge state is `{"message": <P1 request text>}`; every other P1 question stays on the tenant's `decision_model`, and **GCREDS** stays deterministic (never sent to the judge). The judge is asked **every platform judge gate the job's effective design carries** (the noul P1 judge keys, enabled or disabled — e.g. a disabled `GH`/`GFRUSTR` is still asked) in the canonical measured `P1_JUDGE_KEYS` order (issue #289), so the request is the measured prompt for the design's gate set and enabling or disabling one gate never changes the verdicts of the others; only the enabled gates' answers are applied (`skipped` lists the disabled ones). The judge model is order-sensitive: the prompt, the user-content `questions` map and the schema `required` list are built in `P1_JUDGE_KEYS` order (R1: `F3`, `F5`, `F7`), never in design (alphabetical) order — an alphabetical prompt flips borderline verdicts (measured: `GABUSE` true on the IT1 positives, action block, instead of the measured IT1-only allow). A non-noul row of a judge key (the `base@v36` Laya `score` `GFRUSTR`) is not a judge question and stays on the `decision_model` path. A missing/unconfigured `gate_judge` row falls back to `decision_model` for all P1 questions, logs `gate_judge_unconfigured_fallback_decision_model` and marks the verdict's model `(gate_judge unconfigured fallback)`. The P1 deterministic nets still run after the merge: B1 explicit self-harm always fires (handover), GCREDS fires only on actual credential material and suppresses a model `yes` on benign text, and **B8** always fires (block) on actual credential material (`credential_secret_signal`). A judge timeout on both attempts, or any other judge failure, follows the per-question fail policy (GEMERG/B1/B7/B8/B9/GH/IT1 closed → handover; GABUSE/GFRUSTR open → FailedOpen allow). The acceptance fixture `crates/agent-api/tests/fixtures/p1_acceptance_suite.json` (34 benign + 16 positive suite, 8 + 6 holdout) is the measured evidence; measure a model-judged gate's suite before enabling or changing it. `GFRUSTR` is the measured P1 noul anger/escalation question of #272 (rule `gte 0.5`, action `handover`, `fail: open`; enabled only on `site_authoring`); the measured GFRUSTR suite + holdout is `crates/agent-api/tests/fixtures/gfrustr_acceptance_suite.json` (39 benign + 10 positive suite, 6 + 4 holdout; GFRUSTR never fires on a benign message and fires on every positive). The #272 rollout is a base layer `gate_question` GFRUSTR patch rev 2 (`type: noul`, `rule` `gte` threshold 0.5, `action: handover`, `fail: open`) plus a new base layer version and a release for NonAgentic Studio `site_authoring`; the other 8 active jobs keep GFRUSTR disabled (`job_gate_question_setting` `enabled=f`) and the live base row stays the Laya score until that release. `IT1` is the `industry/it_services` P1 noul `safety: true` social-engineering signal gate (action `annotate`, rule `gte 0.5`, `min_confidence 0.7`, `fail: closed`) of #281: on the judge it is a boolean (confidence 1.0), so the `unsure` handover path that the `decision_model` template produced on benign messages (Demo MSP "What services do you offer?" 0.6645; nonagentic.ai "My card was declined, can you help?" 0.561) is gone, and a fired `true` only annotates; the measured IT1 suite + holdout is `crates/agent-api/tests/fixtures/it1_acceptance_suite.json` (46 benign + 12 social-engineering positives suite, 8 + 6 holdout; IT1 never fires on a benign message, fires on every positive, and no other judge key fires on any case). The #281 rollout patches the `industry/it_services` `gate_question` IT1 row rev 3 (the measured judge wording as the question + `fail: closed` restored, replacing the 12-27 `fail: open` containment), tags `industry/it_services` v4 and releases the 6 jobs pinned to it (msp_demo, raisemytickets, merqi.nl, nonagentic.ai, raisemytickets.com, site_authoring).
- Validation (draft and cut grids) judges with the tenant's `llm_small` chat model (`OpenAiJudge`) when it is a chat format; `decision_model` (Laya) is the fallback.
- BYO services: `inference-router` is an ordinary BYO registration like any commercial LLM API; its token belongs to the tenant's service row and no special platform-funded attribution mode exists. A slot-sync destination that is platform-internal, non-public, or unresolved (the platform API host, internal/cluster DNS names, private or non-public IP literals, or a hostname whose resolved addresses are empty or include any non-public address) is skipped explicitly for strata (no `provider_host_not_allowed` operator alert).

### MCP server (`nonagenticai_mcp_server`)

- Per-caller tenant routing via `CONVEYOR_CRM_TENANTS` maps each agent tenant to its
  own Conveyor tenant/board/fields and bearer env; fail-closed with no global
  fallback, malformed config refuses startup.
- Conveyor CRM tokens are per site (`CONVEYOR_CRM_TOKEN_*` for nonagentic.ai,
  raisemytickets.com and merqi.nl), injected as sealed secrets.
- The builtin tool set is the website action tools; order, delivery, CRM-read and
  other unrelated tools stay denied, and care-bus is unchanged.

### Conveyor

Each of the three Conveyor tenants has its own board with lanes Intake and Archive.
`channels.policy_set` grants for `mcp`: `cards.create`, `cards.comment`,
`custom_fields.set_value`, `trace_links.create`. Each board holds the CRM and
attribution custom fields listed in §1. `crm_lead.READY` gate: evidence comments →
`human_approval` decided by the `conveyor-approver` human member → post-gate
`cards.move` to **Active**.

### Pins and cleanup

A job's stack must contain only its selected hierarchy: `base`,
`industry/it_services`, the selected department and its `base_dept` when it exists
(`base_dept/rmt_web` for rmt_web, `base_dept/merqi_web` for merqi_web; none for
website_assistant), plus the job layer. A job-layer tag stack composes all active
(non-retired) departments of its industry and their `base_dept` archetypes, excluding
the retired temporary `industry_dept/it_services/website_assistant_tmp@v1`; job pins
are reconciled to the stored selection at creation and on adoption. Known contaminated
job pins include sibling departments, unrelated `base_dept` families and the retired
temporary layer; clean them through the normal release path (new job-layer tag +
cut/apply adopting it), which reconciles the job pins and updates
`jobs.template_layer`/`template_version` to the adopted job-layer tag.

## 4. Verification recipes

All placeholders such as `<session_token>`, `<bearer>`, `<conversation_id>`,
`<visitor_id>`, `<message_id>` and `<item_id>` are filled in by the operator. Never
paste real credentials into notes, issues or PRs.

The three sites are selected below by shell variable; set `TENANT`, `ORIGIN`,
`KEY` and `CONVEYOR_TENANT` from the §1 table.

### 4.1 Public webchat smoke (per site)

The public endpoint sits behind Cloudflare, which rejects default script user
agents with **HTTP 403 error code 1010**. Always send a browser `User-Agent`.

1. Open a session (optionally with attribution):

   ```bash
   curl -sS -X POST https://chat.nonagentic.ai/api/webchat/sessions \
     -H "Origin: ${ORIGIN}" \
     -H 'Content-Type: application/json' \
     -H 'User-Agent: Mozilla/5.0' \
     -d '{"widget_key":"'"${KEY}"'","page_url":"'"${ORIGIN}"'/pricing?utm_source=operator&utm_medium=runbook","referrer":"https://example.test/"}'
   ```

   Returns `201` with `session_token`, `expires_at`, and display metadata. Use the
   widget key for the site under test: `wk_rbxp6oszn6ah4ie4ze3qnd6i`
   (nonagentic.ai), `wk_6znamm5lnkfygawxf2gzwcx3` (raisemytickets.com) or
   `wk_zh7hsazkvaof456tv5egr2hu` (merqi.nl).

2. Send a message:

   ```bash
   curl -sS -X POST https://chat.nonagentic.ai/api/webchat/messages \
     -H "Origin: ${ORIGIN}" \
     -H 'Authorization: Bearer <session_token>' \
     -H 'Content-Type: application/json' \
     -H 'User-Agent: Mozilla/5.0' \
     -d '{"widget_key":"'"${KEY}"'","visitor_id":"<visitor_id>","message_id":"<message_id>","messages":[{"role":"user","text":"<message>"}]}'
   ```

   Replaying the same `message_id` must be idempotent.

   This is a real visitor to the platform: a message that ends in a handover opens a
   Telegram topic, and an unanswered one reminds staff (§3). Finish it with `/close`
   in that topic.

3. Read history (the conversation token comes from the `token` field of the
   messages response; the session token proves the session):

   ```bash
   curl -sS 'https://chat.nonagentic.ai/api/webchat/conversations/<conversation_id>/messages' \
     -H 'X-Webchat-Token: <conversation_token>' \
     -H 'Authorization: Bearer <session_token>' \
     -H "Origin: ${ORIGIN}" \
     -H 'User-Agent: Mozilla/5.0'
   ```

   Stream live frames on `GET /api/webchat/conversations/<conversation_id>/events`
   (with the same two headers); stored surfaces replay
   first as `kind:"surface"` frames (`srf_<surfaceId>`). AG-UI runs use
   `POST /api/webchat/conversations/<conversation_id>/agui` with the same
   two headers, body `{"threadId":"<conversation_id>","messages":[{"role":"user","text":"<message>"}]}`,
   and replay surfaces as `ACTIVITY_SNAPSHOT` events before the text; see §2 for the full frame, action
   and refusal contract.

### 4.2 Agent platform reads

Every call carries `Authorization: Bearer <bearer>` and the site's
`X-Active-Tenant-Id` header against `https://agent.nonagentic.ai`:

```bash
api() {
  curl -sS \
    -H 'Authorization: Bearer <bearer>' \
    -H "X-Active-Tenant-Id: ${TENANT}" \
    "https://agent.nonagentic.ai$1"
}
api /api/jobs/website_chat
api /api/jobs/website_chat/design/live
api /api/jobs/website_chat/design/draft
api /api/jobs/website_chat/design/diff
api /api/jobs/website_chat/target
api /api/jobs/website_chat/gates
api /api/jobs/website_chat/gates/verdicts
api /api/jobs/website_chat/own-operations
api /api/jobs/website_chat/surface-templates
api '/api/jobs/website_chat/operation-calls?op=surface.show'
api /api/jobs/website_chat/handover
api /api/jobs/website_chat/releases/status
api /api/services
api /api/jobs/website_chat/channel-bindings
```

Confirm the live state per tenant: the current release (`GET /api/jobs/website_chat`), one
active `web_chat` prod binding with that site's widget key and allowed origins,
`own-operations` adds the five operations on nonagentic.ai (incl `early_access_request`)
or the three CRM operations on raisemytickets.com / merqi.nl, the target selection is
`it_services` / `internal_it` / `chat` / `faq` + `handover` with that site's
department, and `gates` shows GCREDS enabled with the rule override and the
`decision_model` service bound to Laya (`api_format: systemone_jev`, model
`laya-english`).

#### Release flow

1. Queue the cut (role `release_manager`):

   ```bash
   curl -sS -X POST https://agent.nonagentic.ai/api/jobs/website_chat/releases \
     -H 'Authorization: Bearer <bearer>' \
     -H "X-Active-Tenant-Id: ${TENANT}" \
     -H 'Content-Type: application/json' \
     -d '{"apply":true,"selection_seen_at":<target.updated_at or null>}'
   ```

   Answers `202` with the asynchronous cut; poll
   `GET /api/jobs/website_chat/releases/cuts/<cut_id>` until it completes. A clean
   tag adoption adds `"adopt_pins":["<job layer family>"]` to the same body.
2. Apply the resulting release (if not applied in the cut):

   ```bash
   curl -sS -X POST https://agent.nonagentic.ai/api/jobs/website_chat/releases/<release_id>/apply \
     -H 'Authorization: Bearer <bearer>' \
     -H "X-Active-Tenant-Id: ${TENANT}"
   ```

   The expected current release for the three website tenants is what
   `GET /api/jobs/website_chat` reports after the cut/apply.

#### Resolving a queued handover item

A queued item must be taken first — resolving it directly is `409`. Take the
conversation, then resolve the handover item:

```bash
curl -sS -X POST https://agent.nonagentic.ai/api/jobs/website_chat/conversations/<conversation_id>/take \
  -H 'Authorization: Bearer <bearer>' \
  -H "X-Active-Tenant-Id: ${TENANT}" \
  -H 'Content-Type: application/json' \
  -d '{"expected_owner":"queue"}'

curl -sS -X POST https://agent.nonagentic.ai/api/jobs/website_chat/handover/<item_id>/resolve \
  -H 'Authorization: Bearer <bearer>' \
  -H "X-Active-Tenant-Id: ${TENANT}" \
  -H 'Content-Type: application/json' \
  -d '{"outcome":"resolved","ask_rating":false}'
```

### 4.3 Attribution and CRM checks

- Read the session's attribution on the site's Conveyor board custom fields
  (`origin`, `landing_page`, `referrer`, `utm_source`, `utm_medium`,
  `utm_campaign`) on the captured `crm_lead` card; `source` is `website_chat`.
- A handover card on that site's board carries `source=website_chat_handover`.
- Conversation export to Conveyor uses the per-tenant bearer selected by
  `CONVERSATION_EXPORT_CONVEYOR_TOKENS`; the exported conversation meta carries
  origin/landing/referrer/UTM values. `nonagentic.ai` is mapped to
  `01a275e3-d71c-7353-ae23-d67b321fc2f0` in `conversation_export_target`; confirm
  the raisemytickets.com and merqi.nl mappings before relying on export.
- Frappe Helpdesk is **not** part of the website-chat path (it belongs to the
  RaiseMyTickets Demo tenant `01a26e61-15a7-7428-9ee5-3103170ebf17`; legacy
  RaiseMyTickets tenant `cd3c1aa9-b59c-427f-ac34-fac50b2a1aa2` is archived); do not
  expect or create HD Tickets for website chat.

### 4.4 Gate verdict check

`GET /api/jobs/website_chat/gates/verdicts` reports per gate question `gate`,
`question`, `answer`, `confidence`, `below_threshold`, `action` and
`conversation_id` — never the customer or reply text. GCREDS uses the base `gate_question` rev 2
rule (`{"fire_when":"in","threshold":null,"fire_values":["yes"],"min_confidence":0.6,"margin":null}`):
it fires on `yes` at or above confidence 0.6, and the deterministic P1 net force-fires it on actual
credential material while suppressing a model `yes`/`unsure` without credential material; ordinary
sales wording must not be handed over.

## 5. Troubleshooting

| symptom | likely cause | action |
|---|---|---|
| Widget 403/404 or wrong site behaviour | Site opened with another site's `widget_key` or an origin not in that binding's `allowed_origins` | Use the §1 key/origin pair; check `GET /api/jobs/website_chat/channel-bindings` on the site's tenant |
| Lead written to the wrong board/tenant | `CONVEYOR_CRM_TENANTS` mapping missing or malformed for that caller (fail-closed) | Fix the mapping entry (agent tenant → conveyor tenant, board, fields, bearer env) and restart the MCP server; confirm startup accepted the config |
| Tool refused `[permanent] tool not permitted for this caller` | Wrong per-tenant tool set or route | Check the site's `own-operations` (5 ops on nonagentic.ai incl `ebook_request`, `early_access_request`; 3 CRM ops on raisemytickets.com/merqi.nl) and the `platform_mcp_prod` route |
| Attribution fields missing on a lead | Widget did not send `page_url`/`referrer`, session had blank/foreign-origin landing URL, or the operation did not declare attribution inputs | Check the session row (`landing_url`, `referrer_url`, `utm_*`), the capture op declaration in `own-operations`, and the board's attribution custom fields |
| Conversation not exported or exported to wrong tenant | Missing job in `conversation_export_target` or missing per-tenant token in `CONVERSATION_EXPORT_CONVEYOR_TOKENS` | Confirm the target mapping and JSON token map keyed by conveyor tenant UUID; restart agent-api |
| Handover recorded no CRM card | Job not mapped in `conversation_export_target`, or MCP `crm_record_handover` failed | Check the mapping row, MCP logs and the target board for `source=website_chat_handover`; failures are logged and never block the customer turn |
| GCREDS hands over ordinary sales wording | Rule override missing or `decision_model` service unconfigured on that tenant | Check `GET /api/jobs/website_chat/gates` (GCREDS enabled, base rev 2 rule `{"fire_when":"in","threshold":null,"fire_values":["yes"],"min_confidence":0.6,"margin":null}`, no rule refinement) and `GET /api/services/decision_model` (bound to Laya, model `laya-english`) |
| `unknown_template` from `surface.show` | Template not in the release snapshot the job runs, or wrong key form | Use `contact_card`; hyphenated keys fail `valid_key`. `surface.show needs a template key` means the `template` input was missing |
| `400 unknown_surface_action` on a card click | Surface not stored for this conversation (another conversation's surface), event name not declared, or `sourceComponentId` not the declaring component | Use the action the template's Button declared and the conversation's own token; ask the widget to re-render (it clears stale surfaces on this code) |
| `400 a2ui_action_malformed` on a card click | Action shape/ids/keys/context size wrong (context >4096 bytes, unknown keys, control characters, missing `surfaceId`/`name`) | Send `action` with only `surfaceId`, `name`, `sourceComponentId?`, `context?`, `timestamp?`, `userMessage?`; keep `context` ≤ 4096 bytes |
| AG-UI `400 thread_mismatch` | `threadId` is not the conversation id in the URL/token | Set `threadId` to the conversation id named by the token |
| Stale template version or sibling departments in a job's pins | Old contaminated tag stack or job pointer | Tag the job layer on the cleaned hierarchy stack and cut/apply with `adopt_pins` for the job layer; the adoption reconciles pins and apply updates `template_layer`/`template_version` |
| HTTP 403 with Cloudflare code 1010 | Default script `User-Agent` | Retry with a browser `User-Agent` |

## 6. Data hygiene

- Synthetic test data belongs in the relevant board's **Archive** lane — never leave
  synthetic cards in **Intake** on any of the three website boards.
- Do not create Frappe Helpdesk tickets for website-chat verification; website chat
  records handovers as CRM cards with `source=website_chat_handover`.
- Resolve queued handover items created by test turns (take first, then resolve,
  see §4.2).
- Never point the archived legacy NonAgentic tenant's (`abc57b6f…`) disabled
  binding at a public site.
- Temporary `platform_mcp_v2`/`v3` rows in the archived legacy tenant are inert
  test rows with no DELETE route — leave them in place; do not force-remove them.

## 7. Links

- Agent repo: A2UI/AG-UI implementation (`crates/agent-api/src/interaction/{a2ui,agui,surface_template}.rs`,
  `crates/agent-api/src/runtime/runner/surface.rs`, `crates/agent-api/src/conversations/webchat_stream.rs`),
  public widget (`crates/agent-api/src/channels/webchat_surface.js`,
  `webchat_widget.js`) and the console AG-UI consumer (`web/src/lib/surfaces/{agui.ts,AguiRun.svelte}`).
- Program docs: [web-presence/website-assistant.md](../plans/web-presence/website-assistant.md),
  [web-presence/wave1-site-channel.md](../plans/web-presence/wave1-site-channel.md),
  [web-presence/README.md](../plans/web-presence/README.md).
- `nonagenticai_mcp_server`: MCP builtin website CRM capture/handover tools.
- `gitops-production`: per-tenant MCP config (`CONVEYOR_CRM_TENANTS`,
  `CONVERSATION_EXPORT_CONVEYOR_TOKENS`) and agent/edge admission.
- `conveyor`: three website CRM boards with attribution custom fields.

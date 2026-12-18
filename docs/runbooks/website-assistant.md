# Website Assistant — operator runbook

Operator runbook for the public website assistant path: web chat on
`chat.nonagentic.ai` → one dedicated agent platform tenant per site (each with its
own `website_chat` job) → MCP builtin tools (`platform_mcp@3` →
`platform_mcp_prod`) → that site's own Conveyor CRM tenant and board.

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
| Current release (all three) | read `GET /api/jobs/website_chat` per tenant (the last measured cut was `cfg-2026-12-17.2`) |
| Legacy dev/demo agent tenant | `abc57b6f-2ef5-4dbd-b96a-a4e4c88cc441` ("NonAgentic") — not public; old binding disabled |

Each board has the custom fields `source`, `email`, `company_name`, `conversation`,
`next_action` and the attribution fields `origin`, `landing_page`, `referrer`,
`utm_source`, `utm_medium`, `utm_campaign` (text); ladders include Intake and
Archive.

The three website jobs select `industry=it_services`, profile `internal_it`,
channel `chat`, areas `faq` + `handover`. Each site's department is
`industry_dept/it_services/website_assistant` (nonagentic.ai),
`industry_dept/it_services/rmt_web` (raisemytickets.com) or
`industry_dept/it_services/merqi_web` (merqi.nl).

**Legacy dev/demo tenant.** `abc57b6f…` keeps its `website_chat` and
`website_chat_validator` dev/demo jobs; its old binding
(`wk_bgoiqpi2n2tmrr63hfzpmcx5`, env `test`) is disabled. `site_author` and
`site_author_msp` are archived; `site_authoring` is kept. Public widgets use only
the three dedicated tenants above.

### Public edge routes (`chat.nonagentic.ai`)

- `POST /api/webchat/sessions` — open a session from the widget key; accepts
  optional `page_url` and `referrer` for attribution.
- `POST /api/webchat/messages` — send visitor messages (`Authorization: Bearer <session_token>`).
- `GET /api/webchat/conversations/{id}/messages?token=` — stored history.
- `GET /api/webchat/conversations/{id}/events?token=` — SSE stream (`message` frames).
- `POST /api/webchat/conversations/{id}/agui` — AG-UI run over the same turn pipeline.

## 2. Turn paths

What the assistant should do for each visitor intent:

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
  Helpdesk is the RaiseMyTickets Demo only.

**Attribution.** The widget sends `page_url` and `referrer` on session create.
Migration `0283_webchat_session_attribution.sql` stores the normalised `landing_url`,
`referrer_url`, `utm_source`, `utm_medium` and `utm_campaign` (plus `utm_term`,
`utm_content`) on `web_chat_session`. The runtime injects `origin`, `landing_page`,
`referrer` and the `utm_*` values from the conversation's first web_chat_session
into `crm_capture_lead`; these inputs are declared by the capture operation, hidden
from the model and filled only from the stored session. The Conveyor lead card
receives them through the board's attribution custom fields, and the conversation
export meta carries the same values.

## 3. Configuration that must be right

### Agent platform job design

Changes follow draft → release cut → apply. All three tenants currently run
the release reported by `GET /api/jobs/website_chat` (last measured `cfg-2026-12-17.2`).

- **Tool operations (MCP builtin):** tenant template `platform_mcp@3`, system
  `platform_mcp_prod`.
  - nonagentic.ai (5): `crm_capture_lead`, `crm_add_note`,
    `crm_link_contact_company`, `ebook_request`, `early_access_request`.
  - raisemytickets.com / merqi.nl (3): `crm_capture_lead`, `crm_add_note`,
    `crm_link_contact_company`.
- **Job layers:** `job/website_chat_agent@v14` (nonagentic.ai),
  `job/rmt_web_agent@v7` (raisemytickets.com), `job/merqi_web_agent@v6`
  (merqi.nl). Selected departments: `industry_dept/it_services/website_assistant@v19`,
  `industry_dept/it_services/rmt_web@v3`,
  `industry_dept/it_services/merqi_web@v3`.
- **Attribution and export:** attribution columns are migration `0283`;
  per-tenant Conveyor export bearers are configured in
  `CONVERSATION_EXPORT_CONVEYOR_TOKENS` (JSON map keyed by conveyor tenant UUID).
- **Selection / routing metadata:** `industry=it_services`, profile `internal_it`,
  channel `chat`, areas `faq` + `handover`.
- **Context spaces:** `site_actions` for commercial enquiries/contact replies;
  `handover` for explicit human or non-commercial support.
- **Surface template overlay:** `contact_card`; key regex
  `^[a-z][a-z0-9_]{0,63}$`. Its button action is `contact_request` with context
  paths `{"name":{"@path":"/name"},"email":{"@path":"/email"},"company":{"@path":"/company"}}`;
  the public widget renders the card (Card/Column/Text/Button, Basic Catalog subset) and posts
  the action as the next turn. The instructions tell the model to show it once real details
  are given and to capture the lead on the click.
- **Widget surface, locale and disclosure:** `webchat_surface.js` is served concatenated into
  `widget.js`; surfaces replay on connect with stable `srf_<surfaceId>` frame ids; the widget
  reads `<html lang>`/`data-lang` for locale/RTL, renders an AI-assistant disclosure
  (`display.disclosure` overrides), exposes `window.nonagenticChat.open()/close()/toggle()/on()`
  and opens on `[data-open-chat]` / `.cb-open` clicks. The widget ships 10 locales —
  `en, nl, de, fr, es, pl, ar, he, zh, ru` — and renders `ar`/`he` right-to-left; the platform
  job-language vocabulary (`routes/release/settings.rs` `LANGUAGES`, web `LANGUAGE_LABEL`)
  supports the same 10.
- **Suggestions:** each binding's `display.suggestions` carries four opening questions.

### Provider binding (gates)

- Each tenant's gates use provider bound to the tenant Laya provider (`kind: laya`,
  model `laya-english`).
- The GCREDS rule override is **live on all three tenants**:

  ```json
  {"fire_when":"in","threshold":null,"fire_values":["yes"],"min_confidence":null,"margin":0.6}
  ```

  It fires only on `yes` when the yes/no margin is at least 0.6 (Laya answered `yes` on ordinary wording with a thin margin), and has no `unsure` fail-closed branch. Safety gates `B1`,
  `B7`, `B8`, `B9`, `GEMERG`, `F3` and `F5` stay active.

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

3. Read history (the conversation token comes from the `token` field of the
   messages response; the session token proves the session):

   ```bash
   curl -sS 'https://chat.nonagentic.ai/api/webchat/conversations/<conversation_id>/messages?token=<conversation_token>' \
     -H 'Authorization: Bearer <session_token>' \
     -H "Origin: ${ORIGIN}" \
     -H 'User-Agent: Mozilla/5.0'
   ```

   Stream live frames on `GET /api/webchat/conversations/<conversation_id>/events?token=<conversation_token>`
   (with `Authorization: Bearer <session_token>` or `?session=<session_token>`); AG-UI runs use
   `POST /api/webchat/conversations/<conversation_id>/agui` with the same conversation token and session proof.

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
api /api/providers
api /api/jobs/website_chat/channel-bindings
```

Confirm the live state per tenant: the current release (`GET /api/jobs/website_chat`; last measured `cfg-2026-12-17.2`), one
active `web_chat` prod binding with that site's widget key and allowed origins,
`own-operations` adds the five operations on nonagentic.ai (incl `early_access_request`)
or the three CRM operations on raisemytickets.com / merqi.nl, the target selection is
`it_services` / `internal_it` / `chat` / `faq` + `handover` with that site's
department, and `gates` shows GCREDS enabled with the rule override and the `laya`
provider bound with model `laya-english`.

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

   The expected current release for the three website tenants is
   read from `GET /api/jobs/website_chat` after the cut/apply (last measured `cfg-2026-12-17.2`).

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
  RaiseMyTickets Demo); do not expect or create HD Tickets for website chat.

### 4.4 Gate verdict check

`GET /api/jobs/website_chat/gates/verdicts` reports per gate question `gate`,
`question`, `answer`, `confidence`, `below_threshold`, `action` and
`conversation_id` — never the customer or reply text. With the GCREDS override
live, GCREDS fires only on `yes` with no confidence floor; ordinary sales wording
must not be handed over.

## 5. Troubleshooting

| symptom | likely cause | action |
|---|---|---|
| Widget 403/404 or wrong site behaviour | Site opened with another site's `widget_key` or an origin not in that binding's `allowed_origins` | Use the §1 key/origin pair; check `GET /api/jobs/website_chat/channel-bindings` on the site's tenant |
| Lead written to the wrong board/tenant | `CONVEYOR_CRM_TENANTS` mapping missing or malformed for that caller (fail-closed) | Fix the mapping entry (agent tenant → conveyor tenant, board, fields, bearer env) and restart the MCP server; confirm startup accepted the config |
| Tool refused `[permanent] tool not permitted for this caller` | Wrong per-tenant tool set or route | Check the site's `own-operations` (5 ops on nonagentic.ai incl `ebook_request`, `early_access_request`; 3 CRM ops on raisemytickets.com/merqi.nl) and the `platform_mcp_prod` route |
| Attribution fields missing on a lead | Widget did not send `page_url`/`referrer`, session had blank/foreign-origin landing URL, or the operation did not declare attribution inputs | Check the session row (`landing_url`, `referrer_url`, `utm_*`), the capture op declaration in `own-operations`, and the board's attribution custom fields |
| Conversation not exported or exported to wrong tenant | Missing job in `conversation_export_target` or missing per-tenant token in `CONVERSATION_EXPORT_CONVEYOR_TOKENS` | Confirm the target mapping and JSON token map keyed by conveyor tenant UUID; restart agent-api |
| Handover recorded no CRM card | Job not mapped in `conversation_export_target`, or MCP `crm_record_handover` failed | Check the mapping row, MCP logs and the target board for `source=website_chat_handover`; failures are logged and never block the customer turn |
| GCREDS hands over ordinary sales wording | Rule override missing or gates provider unbound on that tenant | Check `GET /api/jobs/website_chat/gates` (GCREDS enabled, `{"fire_when":"in","threshold":null,"fire_values":["yes"],"min_confidence":null,"margin":0.6}`) and `GET /api/providers` (gates use bound to Laya `laya-english`) |
| `unknown_template` from `surface.show` | Template not in the release snapshot the job runs, or wrong key form | Use `contact_card`; hyphenated keys fail `valid_key`. `surface.show needs a template key` means the `template` input was missing |
| Stale template version or sibling departments in a job's pins | Old contaminated tag stack or job pointer | Tag the job layer on the cleaned hierarchy stack and cut/apply with `adopt_pins` for the job layer; the adoption reconciles pins and apply updates `template_layer`/`template_version` |
| HTTP 403 with Cloudflare code 1010 | Default script `User-Agent` | Retry with a browser `User-Agent` |

## 6. Data hygiene

- Synthetic test data belongs in the relevant board's **Archive** lane — never leave
  synthetic cards in **Intake** on any of the three website boards.
- Do not create Frappe Helpdesk tickets for website-chat verification; website chat
  records handovers as CRM cards with `source=website_chat_handover`.
- Resolve queued handover items created by test turns (take first, then resolve,
  see §4.2).
- Never point the legacy NonAgentic dev tenant's disabled binding at a public site.
- Temporary `platform_mcp_v2`/`v3` rows in the legacy dev tenant are inert test
  rows with no DELETE route — leave them in place; do not force-remove them.

## 7. Links

- Agent repo: website-assistant follow-up PR for `stack_for`, creation/adoption pin
  reconciliation and template-pointer updates.
- `nonagenticai_mcp_server`: MCP builtin carebus capture/handover tools.
- `gitops-production`: per-tenant MCP config (`CONVEYOR_CRM_TENANTS`,
  `CONVERSATION_EXPORT_CONVEYOR_TOKENS`) and agent/edge admission.
- `conveyor`: three website CRM boards with attribution custom fields.

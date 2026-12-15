# Website Assistant — operator runbook

Operator runbook for the website assistant path on the public website: web chat →
agent platform (tenant **Website Assistant**, jobs `website_chat` and
`website_chat_validator`) → MCP builtin tools → conveyor CRM tenant and Frappe
Helpdesk.

Companion reading: [web chat customer identity](webchat-customer-identity.md) and
`docs/plans/web-presence/wave1-site-channel.md`.

## 1. Topology and public endpoints

| piece | where |
|---|---|
| Public site (embed) | `https://nonagentic.ai` |
| Chat widget | `https://chat.nonagentic.ai/webchat/widget.js` |
| Widget key | `wk_bgoiqpi2n2tmrr63hfzpmcx5` |
| Widget allowed origins | `https://nonagentic.ai`, `http://localhost:5173` |
| Edge public routes | `chat.nonagentic.ai` (below) |
| Agent API | `https://agent.nonagentic.ai`, tenant-scoped by header `X-Active-Tenant-Id` |
| Helpdesk | `https://helpdesk.nonagentic.ai` (Frappe Helpdesk) |
| Agent platform tenant UUID | `abc57b6f-2ef5-4dbd-b96a-a4e4c88cc441` |
| Conveyor tenant "Website Assistant" UUID | `01a275e3-d71c-7353-ae23-d67b321fc2f0` |
| Conveyor CRM board UUID | `01a27934-3192-7c5c-b333-c94079861a6d` |

The CRM board has lanes **Intake** and **Archive**, text fields `source`, `email`,
`company_name`, `conversation`, `next_action`, and a `D5` number.

### Public edge routes (`chat.nonagentic.ai`)

- `POST /api/webchat/sessions` — open a session from the widget key.
- `POST /api/webchat/messages` — send visitor messages (`Authorization: Bearer <session_token>`).
- `GET /api/webchat/conversations/{id}/messages?token=` — stored history.
- `GET /api/webchat/conversations/{id}/events?token=` — SSE stream (`message` frames).
- `POST /api/webchat/conversations/{id}/agui` — AG-UI run over the same turn pipeline.

## 2. Turn paths

What the assistant should do for each visitor intent:

- **Commercial enquiry** — ask for name, email and company, then call
  `crm_capture_lead`. The tool creates a `crm_lead` plus `crm_contact`,
  `crm_company`, trace links and the `conversation` field on the board. It is
  idempotent, sets `source=website_chat`, refuses capture without a real visitor
  email, and the assistant must never claim the lead was saved without tool
  success.
- **Non-commercial support** — call `helpdesk_create_ticket` (creates a Frappe HD
  Ticket stamped with the `[conversation:carebus:conv-…]` marker) or hand over,
  as classified.
- **Explicit human request / handover** — triggered when the turn classifies as
  `request_type=handover` (`site_handover@1` / `case.create{handover}`):
  1. A handover item `HO-n` is created on the `website_chat` job.
  2. The helpdesk worker channel binding on the job (kind `helpdesk`, side
     `worker`, `external_id` `helpdesk.nonagentic.ai#website-assistant`, label
     "Frappe Helpdesk (website assistant)") picks it up. Binding settings carry
     `base_url` = the in-cluster Frappe service and
     `service_user` `agent-connector@nonagentic.ai`.
  3. Frappe creates an HD Ticket keyed with `custom_agent_key` = the handover
     item id, subject `Handover HO-n: …`.
  4. Two Frappe Webhooks report back:
     - `agent-helpdesk-reply-website` — `Communication` `after_insert`, condition
       `doc.reference_doctype=="HD Ticket" and doc.sent_or_received=="Sent"`, URL
       `https://chat.nonagentic.ai/api/channels/helpdesk/webhook/<binding_id>`.
     - `agent-helpdesk-status-website` — `HD Ticket` `on_update`, condition
       `doc.has_value_changed("status")`.
  5. The signed webhook reaches agent-edge, and the staff reply is delivered to
     the webchat visitor. A `Resolved` status closes the handover/case and
     prompts CSAT.

**Staff mapping precondition:** the Frappe replier's email must be an enabled
tenant member holding the `support_agent` role; the platform resolves the staff
member by email. Any other email is not mapped and its reply cannot be delivered.

## 3. Configuration that must be right

### Agent platform job design

Changes follow draft → release cut → apply.

- **Tool operations:** five operations, routed `prod` → `platform_mcp_prod`:
  `crm_capture_lead`, `crm_add_note`, `crm_link_contact_company`,
  `ebook_request`, `helpdesk_create_ticket`.
- **Active template:** `platform_mcp@3` with those 5 operations.
- **Tenant template pins:** `industry_dept/it_services/website_assistant@v17`
  and `job/website_chat_agent@v9` (active release was `cfg-2026-12-15.15` on
  2026-12-15).
- **Routing metadata:** selection `internal_it`; areas `faq` + `handover`;
  channel `chat`.
- **Context spaces:** `site_actions` for commercial enquiries/contact replies;
  `handover` for explicit human or non-commercial support.
- **Surface template overlay:** `contact_card`; key regex
  `^[a-z][a-z0-9_]{0,63}$`.

### Provider binding (gates)

- Tenant LLM provider: kind `laya`, "Laya gates (platform)", models `jev-latest`,
  `laya-english`, `laya-multilingual`, `laya-preview`.
- The `gates` use is bound via `PUT /api/providers/uses/gates` with
  `{provider_id, model}`.
- **Currently unbound** because of the GCREDS fail-closed misfire. The choice
  gate is `no/yes/unsure` with `min_confidence 0.6`: Laya answered `no` at
  confidence `0.0776`, which became `unsure` and failed closed, handing over
  ordinary sales text (verdicts at 15:36Z on 2026-12-15).
- **Fix (after PR #142 merged):** per-job gate override
  `PUT /api/jobs/{job}/gates/GCREDS/rule` with:

  ```json
  {"rule":{"fire_when":"in","threshold":null,"fire_values":["yes"],"min_confidence":null,"margin":null}}
  ```

  This keeps the gate enabled, fires on `yes`, and has no explicit `unsure`
  branch (so it cannot fail closed on an unsure answer). Then cut and apply a
  release. Tracked in issue agent#144 (WSG.1).

  Safety gates `B1`, `B7`, `B8`, `B9`, `GEMERG`, `F3`, `F5` stay active.

### MCP server (`nonagenticai_mcp_server`)

- Builtin scope `AGENT_LICENCE_TOOLS` is the exact allowlist:
  `["crm_capture_lead","crm_add_note","crm_link_contact_company","ebook_request","helpdesk_create_ticket"]`.
  Order, delivery and CRM read tools are denied; care-bus behaviour is unchanged.
- Per-caller tenant routing via env `CONVEYOR_CRM_TENANTS`: a map keyed by caller
  giving that caller's own board, fields and bearer. It is fail-closed with no
  global fallback, unmapped callers are unchanged, and malformed config refuses
  startup.
- `CONVEYOR_CRM_TOKEN_WEBSITE_ASSISTANT` is the tenant's conveyor licence bearer
  used by the MCP server for the website assistant caller; it is injected via the
  gitops encrypted secret `mcp-execution-settings`.

### Conveyor

- `channels.policy_set` grants for `mcp`: `cards.create`, `cards.comment`,
  `custom_fields.set_value`, `trace_links.create`.
- Process catalogue installed (344 processes; `crm_lead.READY/DOING/QA/DONE`
  published).
- `crm_lead.READY` gate: evidence comments → `human_approval` decided by the
  `conveyor-approver` human member → post-gate `cards.move` to **Active**.

### Gitops

- Frappe egress allowlist `CONNECTOR_PRIVATE_TARGETS` for the in-cluster Frappe
  service includes tenant `abc57b6f…` in the agent api/edge/runtime manifests
  (PR #5719).

## 4. Verification recipes

All placeholders such as `<session_token>`, `<bearer>`, `<binding_id>`,
`<conversation_id>` and `<item_id>` are filled in by the operator. Never paste
real credentials into notes, issues or PRs.

### 4.1 Public webchat smoke

The public endpoint sits behind Cloudflare, which rejects default script user
agents with **HTTP 403 error code 1010**. Always send a browser `User-Agent`.

1. Open a session:

   ```bash
   curl -sS -X POST https://chat.nonagentic.ai/api/webchat/sessions \
     -H 'Origin: https://nonagentic.ai' \
     -H 'Content-Type: application/json' \
     -H 'User-Agent: Mozilla/5.0' \
     -d '{"widget_key":"wk_bgoiqpi2n2tmrr63hfzpmcx5"}'
   ```

   Returns `201` with `session_token`, `expires_at`, and display metadata.

2. Send a message:

   ```bash
   curl -sS -X POST https://chat.nonagentic.ai/api/webchat/messages \
     -H 'Origin: https://nonagentic.ai' \
     -H 'Authorization: Bearer <session_token>' \
     -H 'Content-Type: application/json' \
     -H 'User-Agent: Mozilla/5.0' \
     -d '{"widget_key":"wk_bgoiqpi2n2tmrr63hfzpmcx5","visitor_id":"<visitor_id>","message_id":"<message_id>","messages":[{"role":"user","text":"<message>"}]}'
   ```

   Replaying the same `message_id` must be idempotent.

3. Read history (the conversation token comes from the `token` field of the
   messages response; the session token proves the session):

   ```bash
   curl -sS 'https://chat.nonagentic.ai/api/webchat/conversations/<conversation_id>/messages?token=<conversation_token>' \
     -H 'Authorization: Bearer <session_token>' \
     -H 'Origin: https://nonagentic.ai' \
     -H 'User-Agent: Mozilla/5.0'
   ```

   Stream live frames on `GET /api/webchat/conversations/<conversation_id>/events?token=<conversation_token>`
   (with `Authorization: Bearer <session_token>` or `?session=<session_token>`); AG-UI runs use
   `POST /api/webchat/conversations/<conversation_id>/agui` with the same conversation token and session proof.

### 4.2 Agent platform reads

Every call carries `Authorization: Bearer <bearer>` and
`X-Active-Tenant-Id: abc57b6f-2ef5-4dbd-b96a-a4e4c88cc441` against
`https://agent.nonagentic.ai`.

Useful read routes (replace `<job>` with `website_chat` or
`website_chat_validator`):

```bash
api() {
  curl -sS \
    -H 'Authorization: Bearer <bearer>' \
    -H 'X-Active-Tenant-Id: abc57b6f-2ef5-4dbd-b96a-a4e4c88cc441' \
    "https://agent.nonagentic.ai$1"
}
api /api/jobs/<job>
api /api/jobs/<job>/design/live
api /api/jobs/<job>/design/draft
api /api/jobs/<job>/design/diff
api /api/jobs/<job>/target
api /api/jobs/<job>/gates
api /api/jobs/<job>/gates/verdicts
api /api/jobs/<job>/surface-templates
api '/api/jobs/<job>/operation-calls?op=surface.show'
api /api/jobs/<job>/handover
api /api/jobs/<job>/releases/status
api /api/providers
api /api/jobs/<job>/channel-bindings
```

#### Release flow

1. Queue the cut (role `release_manager`):

   ```bash
   curl -sS -X POST https://agent.nonagentic.ai/api/jobs/<job>/releases \
     -H 'Authorization: Bearer <bearer>' \
     -H 'X-Active-Tenant-Id: abc57b6f-2ef5-4dbd-b96a-a4e4c88cc441' \
     -H 'Content-Type: application/json' \
     -d '{"apply":true,"selection_seen_at":<target.updated_at or null>}'
   ```

   Answers `202` with the asynchronous cut; poll
   `GET /api/jobs/<job>/releases/cuts/<cut_id>` until it completes.
2. Apply the resulting release:

   ```bash
   curl -sS -X POST https://agent.nonagentic.ai/api/jobs/<job>/releases/<release_id>/apply \
     -H 'Authorization: Bearer <bearer>' \
     -H 'X-Active-Tenant-Id: abc57b6f-2ef5-4dbd-b96a-a4e4c88cc441'
   ```

#### Resolving a queued handover item

A queued item must be taken first — resolving it directly is `409`. Take the
conversation, then resolve the handover item:

```bash
curl -sS -X POST https://agent.nonagentic.ai/api/jobs/website_chat/conversations/<conversation_id>/take \
  -H 'Authorization: Bearer <bearer>' \
  -H 'X-Active-Tenant-Id: abc57b6f-2ef5-4dbd-b96a-a4e4c88cc441' \
  -H 'Content-Type: application/json' \
  -d '{"expected_owner":"queue"}'

curl -sS -X POST https://agent.nonagentic.ai/api/jobs/website_chat/handover/<item_id>/resolve \
  -H 'Authorization: Bearer <bearer>' \
  -H 'X-Active-Tenant-Id: abc57b6f-2ef5-4dbd-b96a-a4e4c88cc441' \
  -H 'Content-Type: application/json' \
  -d '{"outcome":"resolved","ask_rating":false}'
```

### 4.3 Frappe Helpdesk

Use the Frappe REST API on `https://helpdesk.nonagentic.ai` with an Administrator
session login. The administrator credentials come from the estate's SOPS store;
they are not in this repository.

- The resource path must be URL-encoded: `/api/resource/HD%20Ticket?...`.
- Cloudflare also rejects default script user agents; send a browser `User-Agent`.
- Inspect `name`, `subject`, `status`, `raised_by`, `custom_agent_key`,
  `description` on the HD Ticket.

### 4.4 Gate verdict check

`GET /api/jobs/website_chat/gates/verdicts` reports per gate question `gate`,
`question`, `answer`, `confidence`, `below_threshold`, `action` and
`conversation_id` — never the customer or reply text.

## 5. Troubleshooting

| symptom | likely cause | action |
|---|---|---|
| Ordinary sales message is handed over | `gates` bound with GCREDS `min_confidence 0.6` (Laya `no` @ `0.0776` → `unsure` → fail closed) | Confirm binding state via `GET /api/providers`; apply the GCREDS rule override (WSG.1 / agent#144) and cut/apply a release |
| `409 safety_gate` on `PUT .../gates/GCREDS/rule` | Serving agent-api image predates PR #142 | Wait for the fixed image roll (issue #139 / PR #141, migration 282 checksum restore). A CrashLoopBackOff pod logging `migration 282 was previously applied but has been modified` is the same root cause |
| `unknown_template` from `surface.show` | Template not in the release snapshot the job runs, or wrong key form | Use `contact_card`; hyphenated keys fail `valid_key`. `surface.show needs a template key` means the `template` input was missing |
| Tool refused `[permanent] tool not permitted for this caller` | Caller licence not in `AGENT_LICENCE_TOOLS`, or wrong route/op config | Check the `AGENT_LICENCE_TOOLS` allowlist and the job's tool operation routing (`platform_mcp_prod`, 5 operations) |
| Lead written to the wrong board/tenant | `CONVEYOR_CRM_TENANTS` mapping missing or malformed for that caller (fail-closed) | Fix the mapping entry (board, fields, bearer) and restart the MCP server; confirm startup accepted the config |
| Frappe ticket not created on handover | Worker channel binding missing/misconfigured, tenant missing from Frappe egress allowlist, or staff mapping wrong | Check `GET /api/jobs/website_chat/channel-bindings`; confirm tenant `abc57b6f…` in `CONNECTOR_PRIVATE_TARGETS`; confirm the `support_agent` member email mapping |
| Staff reply not reaching visitor / status not closing | Frappe Webhook condition, URL binding id, edge webhook logs, or secret mismatch | Check `agent-helpdesk-reply-website` (`Communication` `after_insert`, condition `doc.reference_doctype=="HD Ticket" and doc.sent_or_received=="Sent"`, URL `.../webhook/<binding_id>`) and `agent-helpdesk-status-website` (`HD Ticket` `on_update`, `doc.has_value_changed("status")`); ensure webhook secret matches binding credential; inspect edge webhook logs |
| HTTP 403 with Cloudflare code 1010 | Default script `User-Agent` | Retry with a browser `User-Agent` |
| 100 s `runtime_reply_timeout` → `503` on `/api/internal/channel/inbound` | Observed 2026-12-15 13:08Z/13:11Z | Tracked as a separate investigation |

## 6. Data hygiene

- Synthetic test data belongs in the CRM board's **Archive** lane — never leave
  synthetic cards in **Intake**.
- Delete or close any HD Tickets created during verification. Leave other
  tenants' tickets alone.
- Resolve queued handover items created by test turns (take first, then resolve,
  see §4.2).
- The temporary tenant systems `platform_mcp_v2` and `v3` are inert test-env
  rows with no DELETE route — leave them in place; do not force-remove them.

## 7. Links

- Agent repo: issues/PRs #139, #140, #141, #142, #143, #144
- `nonagenticai_mcp_server`: #48, #50, #52
- `gitops-production`: #5708, #5712, #5713, #5716, #5719
- `conveyor`: #2383 (PR #2577)

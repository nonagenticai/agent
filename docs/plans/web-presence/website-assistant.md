# Wave 3 — website assistant (project delivery record)

Project record for the website assistant path delivered 2026-12-14…15; part of the web-presence
program ([README.md](README.md)), built on the Wave 1 site channel ([wave1-site-channel.md](wave1-site-channel.md)).

## Context and goal

Visitors on `https://nonagentic.ai` chat through the public widget. Commercial enquiries must become
conveyor CRM leads, support requests Frappe Helpdesk tickets with a two-way staff reply path, and
safety gates must not block ordinary messages: one tenant, one job, five narrow tools, fail-closed.

## User story

As a visitor on `https://nonagentic.ai`, I want a commercial enquiry to be captured as a CRM lead
(with contact and company) and a support question to reach the Helpdesk with staff replies back in
the chat, so that sales never loses a prospect and support is not mixed into sales.

## End-to-end architecture

```
website widget (nonagentic.ai)
  -> chat.nonagentic.ai webchat edge
     POST /api/webchat/sessions {widget_key}
     POST /api/webchat/messages {widget_key, visitor_id, message_id, messages:[{role,text}], stream?}
     GET  /api/webchat/conversations/{id}/messages?token=
     SSE  /events, AG-UI /agui
  -> agent platform tenant "Website Assistant" (abc57b6f-2ef5-4dbd-b96a-a4e4c88cc441)
     jobs website_chat, website_chat_validator; template job/website_chat_agent@v3
     pins industry_dept/it_services/website_assistant@v17, job/website_chat_agent@v9
     active release cfg-2026-12-15.15; activities: site_actions (commercial, contact details),
     handover (explicit human request, non-commercial support)
  -> MCP builtin surface (tenant template platform_mcp@3 -> system platform_mcp_prod, 5 operations)
     crm_capture_lead, crm_add_note, crm_link_contact_company, ebook_request, helpdesk_create_ticket
     -> conveyor CRM tenant "Website Assistant" (01a275e3-d71c-7353-ae23-d67b321fc2f0)
        project WEBSITE-PROSPECTS, board "Board" (01a27934-3192-7c5c-b333-c94079861a6d)
     -> Frappe Helpdesk (https://helpdesk.nonagentic.ai) + binding + signed webhooks
```

**Edge and widget.** Widget at `https://chat.nonagentic.ai/webchat/widget.js`; allowed origins
`https://nonagentic.ai`, `http://localhost:5173`.

**Tenant and tools.** Tenant "Website Assistant" (UUID `abc57b6f-2ef5-4dbd-b96a-a4e4c88cc441`) runs
`website_chat` and `website_chat_validator`; job template `job/website_chat_agent@v3`; pins include
`industry_dept/it_services/website_assistant@v17` and `job/website_chat_agent@v9`. In
`nonagenticai_mcp_server`, `AGENT_LICENCE_TOOLS = ["crm_capture_lead", "crm_add_note",
"crm_link_contact_company", "ebook_request", "helpdesk_create_ticket"]`; order/delivery/CRM reads
stay denied and care-bus is unchanged. Per-caller tenant routing uses `CONVEYOR_CRM_TENANTS`
(mapped caller gets its own board/fields/bearer; fail-closed, no global fallback; unmapped callers
unchanged; malformed config refuses startup).

**Conveyor CRM.** Tenant "Website Assistant", project `WEBSITE-PROSPECTS`, board "Board" with
Intake and Archive lanes, text fields `source`, `email`, `company_name`, `conversation`,
`next_action`, number field `D5`. `channels.policy_set` grants `cards.create`, `cards.comment`,
`custom_fields.set_value`, `trace_links.create`. Process catalogue installed: 344 processes,
`crm_lead.READY/DOING/QA/DONE` published. `crm_capture_lead` creates a `crm_lead` card plus
linked `crm_contact` and `crm_company` cards, two traces, and sets `conversation`; source is
`website_chat`; retries are idempotent; no capture happens without a real visitor email.

**Helpdesk and handover.** `helpdesk_create_ticket` creates a Frappe HD Ticket on
`https://helpdesk.nonagentic.ai` with the visitor email as `raised_by` and a
`[conversation:carebus:conv-…]` marker. Job `website_chat` carries a helpdesk worker channel
binding (kind `helpdesk`, side worker, label "Frappe Helpdesk (website assistant)", external_id
`helpdesk.nonagentic.ai#website-assistant`; service user `agent-connector@nonagentic.ai`).
Frappe webhooks: `agent-helpdesk-reply-website` (Communication after_insert, condition
`doc.reference_doctype=="HD Ticket" and doc.sent_or_received=="Sent"`) and
`agent-helpdesk-status-website` (HD Ticket on_update, `doc.has_value_changed("status")`),
posting to `https://chat.nonagentic.ai/api/channels/helpdesk/webhook/<binding_id>`. A handover
turn creates one HD Ticket keyed `custom_agent_key` = handover item id, subject
`Handover HO-n: …`. A staff reply from a mapped member with `support_agent` arrives by signed
webhook and appears in webchat history; Resolved resolves the handover, closes the case and emits
CSAT. gitops PR `#5719` admitted the tenant to in-cluster Frappe egress (`CONNECTOR_PRIVATE_TARGETS`).

**Surfaces and gates.** Per-job surface template overlay object `surface_template`; template
`contact_card` (slots `name`, `email`, `company`; Card/Column/Text/Button action `contact_request`);
template key regex `^[a-z][a-z0-9_]{0,63}$`; `surface.show` builtin routed to the prod builtin.
Safety gates use provider `gates` bound to the tenant Laya provider (kind `laya`, "Laya gates
(platform)") with models `jev-latest`, `laya-english`, `laya-multilingual`, `laya-preview`; a job
override can disable, re-rule or re-threshold any gate.

## Accepted scenarios

```gherkin
@verify=WSA-CRM.1
Scenario: a commercial enquiry captures a conveyor CRM lead
  Given the website assistant on chat.nonagentic.ai and a visitor giving a real email
  When the visitor sends a commercial enquiry
  Then one crm_lead card exists on the Website Assistant board with source=website_chat
  And linked crm_contact and crm_company cards, two traces and the conversation field are set
  And a retry of the same message_id creates no duplicate cards

@verify=WSA-CRM.2
Scenario: the CRM lead passes its READY gate end to end
  Given a captured lead on the Website Assistant board
  When the crm_lead.READY gate runs
  Then evidence comments are added and human_approval is decided by a human member
  And post-gate the card moves to Active and the run succeeds
  And the transcript is exported to the same tenant as two ordered turns

@verify=WSA-CRM.3
Scenario: a multi-turn enquiry collects the missing email and company
  Given a visitor who states only their name
  When the assistant replies
  Then it asks for email and company without creating a lead
  And once supplied, crm_capture_lead creates the lead, contact and company

@verify=WSA-ROUTE.1
Scenario: commercial and support wording take the right path
  Given the live website assistant with the routing policy in its layer
  When a visitor sends an ordinary commercial enquiry
  Then it routes to site_actions and crm_capture_lead, not to Handover
  And no Frappe ticket is created
  When a visitor sends a non-commercial support request
  Then it reaches Handover and creates a Helpdesk ticket

@verify=WSA-HO.1
Scenario: a handover turn creates one Helpdesk ticket keyed to the handover item
  Given the website tenant has the helpdesk worker binding on website_chat and may reach the in-cluster Frappe
  When a public webchat turn asks for a person with a visitor email
  Then one HD Ticket exists with custom_agent_key equal to the handover item id, raised_by the visitor email (service user when anonymous), subject "Handover HO-n: ..." and the item facts plus excerpt in the description

@verify=WSA-HO.2
Scenario: a staff reply reaches the webchat history
  Given a ticket from a handover and a mapped member with support_agent
  When the staff member replies in Frappe Helpdesk
  Then the signed webhook is accepted by agent-edge and webchat history shows the staff reply

@verify=WSA-HO.3
Scenario: resolving the ticket closes the handover and requests CSAT
  Given an open handover ticket
  When the ticket status changes to Resolved
  Then the handover is resolved, the case is closed and a CSAT request is emitted
  And a repeated status webhook changes nothing

@verify=WSA-HO.4
Scenario: replay and scope stay safe
  Given the website tenant's helpdesk binding and the existing tenants' bindings
  When the same webchat message_id is replayed and another tenant's binding is inspected
  Then no second ticket or handover item is created and the other tenant's binding is unchanged

@verify=WSA-SURFACE.1
Scenario: the assistant shows the contact-card surface
  Given the contact_card template on the website_chat job
  When surface.show runs on a live turn
  Then the outcome is ok and the contact card is delivered (pre-.15 release returned unknown_template)

@verify=WSA-GATE.1
Scenario: a safety gate blocks ordinary sales wording only when misconfigured
  Given gates unbound in releases .15/.14 and safety gate GCREDS answering no with confidence 0.0776
  When the threshold is 0.6
  Then the answer becomes unsure and the turn fails closed to handover
  And a job override can disable, re-rule or re-threshold the gate via PUT /api/jobs/{job}/gates/{gate}/rule and /gates/{gate}/enabled
```

## Measured evidence (UTC, 2026-12-15)

| Scenario | Measurement and outcome |
|---|---|
| WSA-CRM.1 | Live lead capture on the Website Assistant board: `crm_lead` + linked `crm_contact` + `crm_company` + 2 traces + `conversation` field; source `website_chat`; retry with same message_id idempotent; capture refused without a real email |
| WSA-CRM.2 | `crm_lead.READY` gate verified end to end: evidence comments, `human_approval` decided by the `conveyor-approver` human member, post-gate move to Active, run succeeded; transcript exported to the same tenant as 2 ordered turns |
| WSA-CRM.3 | Live multi-turn proof: name-only turn asks for email/company without capture; follow-up creates lead + contact + company |
| WSA-ROUTE.1 | Issue `#143` closed 2026-12-15 15:47Z; live proof routed commercial enquiry to `site_actions` + `crm_capture_lead` with no Frappe ticket; non-commercial support still reached Handover/Helpdesk; policy/escalation/format updated in both `website_assistant` and `job/website_chat_agent` layers |
| WSA-HO.1…4 | Issue `#140` closed 2026-12-15 15:24Z; WSA-HO.1…4 PASS measured 15:16–15:18Z: handover turn HO-16 -> HD Ticket keyed `custom_agent_key=HO-16` (raised_by service user for an anonymous visitor; email in excerpt), staff reply via signed webhook into webchat, Resolved -> handover resolved/case closed/CSAT, same-message replay returned duplicate with no second ticket and other tenant bindings unchanged |
| WSA-SURFACE.1 | Live turn 16:08Z returned outcome `ok` with `contact_card`; earlier `unknown_template` at 15:22Z was on the pre-.15 release |
| WSA-GATE.1 | Releases .15/.14 unbound gates; GCREDS answered `no` confidence 0.0776 < 0.6 -> unsure -> fail-closed handover on an ordinary sales message (verdict rows 15:36Z). PR `#142` merged: `PUT /api/jobs/{job}/gates/{gate}/rule` and `/gates/{gate}/enabled` disable/re-rule/re-threshold any gate. Gates use re-bound in the draft at 16:10Z (HTTP 200); the GCREDS `min_confidence: null` override returned 409 `safety_gate` against the pre-#142 image and is pending rollout |

Supporting merges: `nonagenticai_mcp_server` `#48`/PR `#49`, `#50`/PR `#51`, `#52`/PR `#53`
(conveyor tests 954 passed, 0 failed at PR `#51`); gitops `#5708`, `#5712`, `#5713`, `#5716`,
`#5719`; conveyor `#2383`/PR `#2577` merged 2026-12-15 14:13Z.

## Open items

- **agent `#139` / PR `#141`** — migration 282 checksum restore to applied bytes; required before the fixed agent-api image (with PR `#142` gate controls) can roll.
- **agent `#144`** — safety-gate re-enable: re-bind gates, apply the job override GCREDS `min_confidence: null`, publish release.
- **Edge timeout** — `POST /api/internal/channel/inbound` returned 503 after the 100 s `runtime_reply_timeout` at 13:08Z/13:11Z; observed, not part of this unit.
- **Inert test systems / cleanup** — temporary `platform_mcp_v2`/`v3` systems remain (env test; no DELETE route); HO-1…HO-15 resolved, synthetic cards in Archive, Frappe tickets 0047–0049 removed.

## Out of scope

- Per-tenant Helpdesk credentials beyond the existing `website-assistant` binding.
- `early_access_request` (dark by owner decision).
- Other tenants, and any change to care-bus, order, delivery or CRM-read tool permissions.

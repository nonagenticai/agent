# Wave 3 — website assistant (project delivery record)

Project record for the website assistant path, updated 2026-12-16 for the multi-tenant
topology; part of the web-presence program ([README.md](README.md)), built on Wave 1
([wave1-site-channel.md](wave1-site-channel.md)).

## Context and goal

Three public sites each run a dedicated website assistant: `nonagentic.ai`,
`raisemytickets.com` and `merqi.nl`. Each site has its own agent tenant, its own
`website_chat` job, its own Conveyor CRM tenant/board and its own public widget key.
Visitors chat through `https://chat.nonagentic.ai/webchat/widget.js`, turn questions
into Conveyor CRM leads with attribution, and hand human requests to the CRM as a
handover card. There is no Frappe Helpdesk ticket in the website-chat path: Frappe
Helpdesk belongs to the RaiseMyTickets Demo tenant (`01a26e61-15a7-7428-9ee5-3103170ebf17`)
only; the legacy RaiseMyTickets tenant `cd3c1aa9-b59c-427f-ac34-fac50b2a1aa2` is archived.

## User story

As a visitor on a public site (`nonagentic.ai`, `raisemytickets.com` or `merqi.nl`),
I want a commercial enquiry captured as a CRM lead on that site's own board and a
request for a person recorded there as a handover card, with the page and campaign
that brought me in, so that each site's sales pipeline is separate and nothing is
mixed into another site's CRM.

## End-to-end architecture

```
website widget (site origin + public widget key)
  -> chat.nonagentic.ai webchat edge
     POST /api/webchat/sessions {widget_key, page_url?, referrer?}
     POST /api/webchat/messages {widget_key, visitor_id, message_id, messages:[{role,text}], stream?}
     GET  /api/webchat/conversations/{id}/messages  (X-Webchat-Token + session Bearer)
     GET  /api/webchat/conversations/{id}/events    (the same headers)
     POST /api/webchat/conversations/{id}/agui
  -> one dedicated agent platform tenant per site, each with its own website_chat job
     jobs website_chat; selection industry it_services, profile internal_it, channel chat,
     areas faq + handover
  -> MCP builtin surface (platform_mcp@6 on nonagentic.ai, platform_mcp@3 on the other two -> system platform_mcp_prod)
     nonagentic.ai: 5 operations — crm_capture_lead, crm_add_note,
       crm_link_contact_company, ebook_request, early_access_request
     raisemytickets.com / merqi.nl: 3 operations — crm_capture_lead, crm_add_note,
       crm_link_contact_company
     -> each site's own Conveyor CRM tenant + board (source=website_chat for leads,
        source=website_chat_handover for handovers via crm_record_handover)
```

### Dedicated tenants and sites

| site | agent tenant UUID | job UUID (`website_chat`) | conveyor tenant UUID | conveyor board UUID | widget key |
|---|---|---|---|---|---|
| `https://nonagentic.ai` | `01a27d3f-14d0-7071-9340-623d880bb12a` | `01a27d40-09b4-7835-ba62-6c10093177a4` | `01a275e3-d71c-7353-ae23-d67b321fc2f0` | `01a27934-3192-7c5c-b333-c94079861a6d` | `wk_rbxp6oszn6ah4ie4ze3qnd6i` |
| `https://raisemytickets.com` | `01a27d9d-ef20-7585-8e01-49964ab2d32d` | `01a27d9f-3981-77e5-ba7c-9d366641424e` | `01a27d9f-60c3-7413-b929-a4664e54bf92` | `01a27da4-08e9-7fde-a6ac-5ec3c9e17218` | `wk_6znamm5lnkfygawxf2gzwcx3` |
| `https://merqi.nl` | `01a27da6-ec40-712e-be2a-6ed91563e543` | `01a27da7-9969-72bc-a05d-de939984754a` | `01a27da9-1b86-71be-a64b-4441298f63b3` | `01a27dab-7548-78c7-a141-00b35c765155` | `wk_zh7hsazkvaof456tv5egr2hu` |

All three jobs run the release read from `GET /api/jobs/website_chat` per tenant; the cut id
changes on every release, so read it per tenant before reporting it. The widget keys are public
embed identifiers; no secret is recorded here.

**Edge and widget.** The widget is served at
`https://chat.nonagentic.ai/webchat/widget.js`. Each site's binding admits its own
origins: `https://nonagentic.ai`, `http://localhost:5173` and `https://commonpractice.nonagentic.ai`
for nonagentic.ai; `https://raisemytickets.com` and `https://www.raisemytickets.com` for
raisemytickets.com; `https://merqi.nl` and `https://www.merqi.nl` for merqi.nl.

**Legacy and production tenants (live 2026-12-22).** Agent tenant
`abc57b6f-2ef5-4dbd-b96a-a4e4c88cc441` ("NonAgentic") is archived. Its old
website-chat binding (`wk_bgoiqpi2n2tmrr63hfzpmcx5`, env `test`) is disabled and
its `website_chat` / `website_chat_validator` jobs are archived; no public site
uses them. Jobs `site_author` and `site_author_msp` are archived;
`site_authoring` moved to the new dedicated production tenant "NonAgentic Studio"
and is production chat-bridge infrastructure. The Frappe Helpdesk webhook binding
is on the RaiseMyTickets Demo tenant `01a26e61-15a7-7428-9ee5-3103170ebf17`; the
legacy RaiseMyTickets tenant `cd3c1aa9-b59c-427f-ac34-fac50b2a1aa2` is archived.

**Tools and MCP.** Website chat calls the MCP builtin surface through system
`platform_mcp_prod`; `nonagentic.ai` uses tenant template `platform_mcp@6` and the other two
use `platform_mcp@3`. `nonagentic.ai` exposes
the five operations `crm_capture_lead`, `crm_add_note`, `crm_link_contact_company`,
`ebook_request` and `early_access_request`; `raisemytickets.com` and `merqi.nl` expose the three operations
`crm_capture_lead`, `crm_add_note` and `crm_link_contact_company`. `crm_capture_lead`
creates a `crm_lead` card plus linked `crm_contact` and `crm_company` cards, two
traces, and sets `source=website_chat`, `email`, `company_name`, `conversation` and
the attribution fields; retries are idempotent and capture refuses a missing real
visitor email. No website-chat operation targets Frappe Helpdesk. All three jobs carry live
`escalation`/`format` instruction overrides and an assistant system prompt (2026-12-21) that
state the commercial-lead routing rule and require `tool_crm_capture_lead` in the same turn
before any reply claims capture; website knowledge sources are refreshed manually while
scheduled resync is off by policy D82.

**Handover.** A handover (explicit human request or non-commercial support) records
a CRM card on the site's own board through the MCP builtin `crm_record_handover`
with source `website_chat_handover`; it does not create a Frappe Helpdesk ticket.
Frappe Helpdesk remains a separate product surface for the RaiseMyTickets Demo
tenant (`01a26e61-15a7-7428-9ee5-3103170ebf17`; legacy RaiseMyTickets tenant
`cd3c1aa9-b59c-427f-ac34-fac50b2a1aa2` archived).

**Attribution.** The widget sends `page_url` and `referrer` when opening a webchat
session. Migration `0283_webchat_session_attribution.sql` stores the normalised
`landing_url`, `referrer_url`, `utm_source`, `utm_medium` and `utm_campaign` (and
`utm_term` / `utm_content`) on `web_chat_session`. The runtime injects `origin`,
`landing_page`, `referrer` and the `utm_*` values from the conversation's first
web_chat_session into `crm_capture_lead` (declared inputs only; never model-chosen).
Conversation export uses per-tenant tokens configured through
`CONVERSATION_EXPORT_CONVEYOR_TOKENS` (JSON map keyed by conveyor tenant UUID),
and the export metadata carries the same origin/landing/referrer/UTM values. All
three Conveyor boards hold the attribution custom fields `origin`, `landing_page`,
`referrer`, `utm_source`, `utm_medium` and `utm_campaign` (plus `source`, `email`,
`company_name`, `conversation`, `next_action`).

**Pins and templates.** The clean hierarchy for a job is only `base`,
`industry/it_services`, the selected department (`industry_dept/it_services/…`) and
the selected department's `base_dept` when it exists (`base_dept/rmt_web` for
rmt_web, `base_dept/merqi_web` for merqi_web; none for website_assistant), plus the
job layer. The job-layer families are `job/website_chat_agent` (nonagentic.ai),
`job/rmt_web_agent` (raisemytickets.com) and `job/merqi_web_agent` (merqi.nl); the
selected departments are `industry_dept/it_services/website_assistant`,
`industry_dept/it_services/rmt_web` and `industry_dept/it_services/merqi_web`. The
version numbers move with every clean cut/adoption — read the current `template` and
`pins` from `GET /api/jobs/website_chat` per tenant rather than hard-coding a version.
A job-layer tag stack composes every active (non-retired) department of its industry
and their `base_dept` archetypes; the retired temporary
`industry_dept/it_services/website_assistant_tmp@v1` is excluded. Job pins are
reconciled to the job's stored selection at creation and when a job-layer tag is
adopted, so a job holds only its selected hierarchy. Contaminated pins (sibling
departments, unrelated `base_dept` families and the retired temporary layer) and stale
`jobs.template_layer`/`template_version` pointers are being cleaned by cutting/adopting
a new job-layer tag through the normal release path, not by raw DB edits.

**Surfaces and gates.** Per-job surface template overlay object `surface_template`;
template `contact_card` (slots `name`, `email`, `company`; Card/Column/Text/Button
action `contact_request`); template key regex `^[a-z][a-z0-9_]{0,63}$`; `surface.show`
builtin routed to the prod builtin. The public A2UI frame/action/AG-UI contract and
refusal codes are in `docs/runbooks/website-assistant.md` §2; the admin console's
AG-UI consumer (`web/src/lib/surfaces/agui.ts`, `AguiRun.svelte`) parses the same
`ACTIVITY_SNAPSHOT` surface snapshots and renders them with the shared renderer.
Safety gates use provider `gates` bound to each
tenant's Laya provider (`kind: laya`, model `laya-english` on all three). The GCREDS
rule override is live on all three tenants:

```json
{"fire_when":"in","threshold":null,"fire_values":["yes"],"min_confidence":null,"margin":0.6}
```

Safety gates `B1`, `B7`, `B8`, `B9`, `GEMERG`, `F3` and `F5` stay active.

## Accepted scenarios

```gherkin
@verify=WSA-TENANT.1
Scenario: each site has its own tenant, job, board and widget key
  Given the three dedicated website tenants nonagentic.ai, raisemytickets.com and merqi.nl
  When a visitor opens a session on each site's public widget key
  Then the turn runs that site's own website_chat job and writes to that site's own Conveyor tenant
  And the archived legacy NonAgentic tenant's disabled binding is not used

@verify=WSA-CRM.1
Scenario: a commercial enquiry captures a CRM lead on the site's own board
  Given a visitor on any of the three website tenants giving a real email
  When the visitor sends a commercial enquiry
  Then one crm_lead card exists on that tenant's board with source=website_chat
  And linked crm_contact and crm_company cards, two traces and the conversation field are set
  And a retry of the same message_id creates no duplicate cards

@verify=WSA-CRM.2
Scenario: the CRM lead passes its READY gate end to end
  Given a captured lead on any website tenant's board
  When the crm_lead.READY gate runs
  Then evidence comments are added and human_approval is decided by a human member
  And post-gate the card moves to Active and the run succeeds
  And the transcript is exported to the same Conveyor tenant as two ordered turns

@verify=WSA-CRM.3
Scenario: a multi-turn enquiry collects the missing email and company
  Given a visitor who states only their name
  When the assistant replies
  Then it asks for email and company without creating a lead
  And once supplied, crm_capture_lead creates the lead, contact and company

@verify=WSA-ROUTE.1
Scenario: commercial and handover wording take the right path
  Given any live website assistant with the routing policy in its layers
  When a visitor sends an ordinary commercial enquiry
  Then it routes to site_actions and crm_capture_lead, not to handover
  And no Frappe ticket is created
  When a visitor asks for a person or sends non-commercial support wording
  Then it reaches handover and records a CRM card with source=website_chat_handover
  And still no Frappe Helpdesk ticket is created

@verify=WSA-HO.1
Scenario: a handover turn records one CRM card via crm_record_handover
  Given a website tenant's job is mapped in conversation_export_target to its Conveyor tenant
  When a public webchat turn requests a human
  Then one CRM card exists on that site's board with source=website_chat_handover
  And it carries the handover id, reason, visitor facts and a short transcript excerpt
  And no Frappe Helpdesk ticket is created

@verify=WSA-ATTR.1
Scenario: website attribution is stored on the session and reaches the CRM lead
  Given the widget opens a session with page_url and referrer on an allowed origin
  When migration 0283 stores the session attribution and the assistant calls crm_capture_lead
  Then landing_url, referrer_url and the UTM values are stored on web_chat_session
  And the runtime injects origin, landing_page, referrer and utm_* into crm_capture_lead
  And the Conveyor lead card carries the attribution custom fields

@verify=WSA-EXPORT.1
Scenario: the conversation transcript exports to the site's own Conveyor tenant
  Given per-tenant tokens in CONVERSATION_EXPORT_CONVEYOR_TOKENS and the job's conversation_export_target
  When a conversation is exported to Conveyor
  Then it lands in the matching site's Conveyor tenant with origin, landing_url, referrer_url and UTM meta

@verify=WSA-SURFACE.1
Scenario: the assistant shows the contact-card surface
  Given the contact_card template on the website_chat job
  When surface.show runs on a live turn
  Then the outcome is ok and the contact card is delivered

@verify=WSA-GATE.1
Scenario: the reply and request gates judge with the measured gate set
  Given the gates use the tenant decision_model (Laya laya-english; laya-multilingual on CommonPractice Coaching)
    and the dedicated gate_judge service (inference-router local-llm) for R1 F3/F5/F7 and the P1 judge gates
  And GCREDS is the library rule fire_when=in, fire_values=["yes"], min_confidence=0.6 with its deterministic net
  And the three public tenants enable GEMERG, B1, B7, B8, B9, GABUSE, IT1, GCREDS, F3, F5 and F7 (GH and GFRUSTR disabled)
  When GCREDS answers no at low confidence on ordinary sales wording
  Then the answer does not fire and the turn is not failed closed to handover
  And the platform's own templates (the failed and handover notices, FAQ_FALLBACK) are never gated by R1

@verify=WSA-RELEASE.1
Scenario: all three website tenants run the current release
  Given the current release of the three website tenants
  When each website_chat job's current release and selection are read
  Then all three report that release as current with no selection error
```

## Measured evidence (UTC, 2026-12-16)

| Scenario | Measurement and outcome |
|---|---|
| WSA-TENANT.1 | Live agent platform tenants `nonagentic.ai`, `raisemytickets.com` and `merqi.nl` each have one `website_chat` job with an active `web_chat` prod binding for its own origin and public widget key (`wk_rbxp6oszn6ah4ie4ze3qnd6i`, `wk_6znamm5lnkfygawxf2gzwcx3`, `wk_zh7hsazkvaof456tv5egr2hu`); legacy `NonAgentic` tenant `abc57b6f-2ef5-4dbd-b96a-a4e4c88cc441` is archived with its `website_chat`/`website_chat_validator` jobs and disabled binding; `site_author`/`site_author_msp` are archived and `site_authoring` is production chat-bridge infrastructure in the new dedicated production tenant "NonAgentic Studio"; Frappe Helpdesk webhook binding is on RaiseMyTickets Demo `01a26e61-15a7-7428-9ee5-3103170ebf17` (legacy RaiseMyTickets `cd3c1aa9-b59c-427f-ac34-fac50b2a1aa2` archived) |
| WSA-CRM.1 | On the three boards (`website-assistant`, `raisemytickets-web`, `merqi-web`), `crm_capture_lead` creates `crm_lead` + linked `crm_contact` + `crm_company` + 2 traces + `conversation` with `source=website_chat`, idempotent on the same `message_id`; every board holds the attribution fields `origin`, `landing_page`, `referrer`, `utm_source`, `utm_medium`, `utm_campaign` |
| WSA-CRM.2 | `crm_lead.READY` gate verified end to end on the original Website Assistant board: evidence comments, `human_approval` decided by the `conveyor-approver` human member, post-gate move to Active, run succeeded; transcript exported to the same Conveyor tenant as 2 ordered turns |
| WSA-CRM.3 | Live multi-turn proof: name-only turn asks for email/company without capture; follow-up creates lead + contact + company |
| WSA-ROUTE.1 | Routing policy in the `website_assistant`, `rmt_web` and `merqi_web` layers: commercial enquiry routes to `site_actions` + `crm_capture_lead`; handover/support routes to handover, which records a CRM card with `source=website_chat_handover` via `crm_record_handover`; no Frappe Helpdesk ticket is created by website chat |
| WSA-HO.1 | Every handover converges on `handover::notify_workers`; for jobs mapped in `conversation_export_target` it calls the MCP builtin `crm_record_handover` with source `website_chat_handover`, handover id, reason, visitor facts and a short transcript excerpt; unmapped jobs never write to a CRM |
| WSA-ATTR.1 | Widget sends `page_url` and `referrer` on session create; migration `0283` stores normalised `landing_url`, `referrer_url`, `utm_source`, `utm_medium`, `utm_campaign`; runtime injects `origin`, `landing_page`, `referrer` and `utm_*` into `crm_capture_lead` from the first `web_chat_session` (declared inputs only, model values dropped) |
| WSA-EXPORT.1 | Conversation export reads per-tenant bearer tokens from `CONVERSATION_EXPORT_CONVEYOR_TOKENS` (keyed by conveyor tenant UUID) and includes origin/landing_url/referrer_url/UTM keys in the Conveyor conversation meta |
| WSA-SURFACE.1 | Live turn returned outcome `ok` with `contact_card`; an earlier turn returned `unknown_template` before the template was in the release |
| WSA-GATE.1 | Live on the three public tenants (2026-12-29, build `0671952f`): `decision_model` = Laya `laya-english` (`laya-multilingual` on CommonPractice Coaching) and `gate_judge` = inference-router `local-llm` on all 8 active tenants; GCREDS library rule `{"fire_when":"in","threshold":null,"fire_values":["yes"],"min_confidence":0.6,"margin":null}` (0 rule/option refinements on active jobs; the 31 remaining rule refinements are on 2 archived tenants); enabled on nonagentic.ai / raisemytickets.com / merqi.nl: GEMERG, B1, B7, B8, B9, GABUSE, IT1, GCREDS, F3, F5, F7 (GH and GFRUSTR disabled); IT1 `industry/it_services` rev 3 `fail: closed`, layer v4, 6 jobs released; R1 gates model-authored replies only (platform templates skipped, #298) |
| WSA-RELEASE.1 | `GET /api/jobs/website_chat` reports a current release on all three tenants, each with selection `industry=it_services`, profile `internal_it`, channel `chat`, areas `faq` + `handover`, and no selection error (read the cut id live per tenant) |

Supporting merge history is recorded in the agent, `nonagenticai_mcp_server`, conveyor
and gitops repositories; the live facts above were read from the agent platform API
and the Conveyor boards on 2026-12-16.

## Open items

- **Pin cleanup rollout** — close the remaining contaminated pins (sibling
  departments, unrelated `base_dept/*`, retired
  `industry_dept/it_services/website_assistant_tmp@v1`) and refresh stale
  `jobs.template_layer`/`template_version` pointers by tagging each job layer and
  cutting/applying/adopting the new tag on the three jobs. The `stack_for`
  active-industry stack, creation/adoption pin reconciliation and apply pointer update
  are delivered in agent PR #150; the remaining work is the data rollout on the
  three jobs.
- **conversation_export_target coverage** — confirm every website job has its own
  mapping row to its Conveyor tenant (nonagentic.ai is mapped; verify
  raisemytickets.com and merqi.nl before claiming export for them).
- **Inert legacy test systems / cleanup** — old temporary `platform_mcp_v2`/`v3`
  systems in the archived legacy NonAgentic tenant (`abc57b6f-2ef5-4dbd-b96a-a4e4c88cc441`)
  remain inert test rows; its binding stays disabled.

## Out of scope

- Frappe Helpdesk for website chat: website chat has no helpdesk path. Frappe
  Helpdesk is only the RaiseMyTickets Demo surface (`01a26e61-15a7-7428-9ee5-3103170ebf17`;
  legacy RaiseMyTickets tenant `cd3c1aa9-b59c-427f-ac34-fac50b2a1aa2` archived).
- Per-tenant Helpdesk credentials and webhooks for website chat.
- Any change to care-bus, order, delivery or CRM-read tool permissions.

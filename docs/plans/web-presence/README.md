# Web presence — program index

Program overview of the web-presence delivery: the public sites' chat edge, the agent platform's
site channel and A2UI surfaces, Poppy 1.0 identity, and the website assistant tenant.

- **Status:** active, Wave 3 website assistant path delivered 2026-12-15
- **Scope date:** 2026-12-15
- **Owner plan:** web-presence waves on `lane/web-presence` and the website assistant project
  (`website-assistant.md`)

## Waves

| Wave | Document | Owner / repos | Status (2026-12-15) |
|---|---|---|---|
| 0 | `site-parity-inventory.md` in `nonagenticai/conveyor` (`#2383`, PR `#2577`) | conveyor | delivered; inventory measured 2026-12-12, issue closed 2026-12-15 14:13Z |
| 1 | [wave1-site-channel.md](wave1-site-channel.md) | agent (`#128`, `#131`, `#132`) | delivered; issues merged 2026-12-14 (`#128` 13:42Z, `#131` 19:48Z, `#132` 20:46Z) |
| 2 | [wave2-poppy.md](wave2-poppy.md) | agent | in progress; P1b/P2b/P2c evidence recorded 2026-12-13, P2/P3 scenarios pending their suite run per the document |
| 3 | [website-assistant.md](website-assistant.md) | agent, `nonagenticai_mcp_server`, conveyor, gitops | delivered 2026-12-14…15; CRM capture, CRM handover and commercial routing verified live; GCREDS override live on all three tenants; remaining open items are listed in the project record |

Wave 3 is the first live delivery built on the Wave 1 site channel: the public widgets on
`https://nonagentic.ai`, `https://raisemytickets.com` and `https://merqi.nl` reach each
site's own website assistant job through `chat.nonagentic.ai`.

## Scope

- Public site chat edge and A2UI surfaces: widget, session/message/stream/AG-UI routes, per-job
  surface templates (`surface.show`).
- Poppy 1.0 identity: discovery, Session verification, conversations, tasks, feedback and retention.
- The website assistant tenant: commercial lead capture into the conveyor CRM, support handover as a
  CRM card (`source=website_chat_handover` via `crm_record_handover`), safety gates and typed
  contact-card surface. Website chat has no Frappe Helpdesk path; Frappe Helpdesk belongs to the
  RaiseMyTickets Demo.
- Conveyor authoring path and the site/chat-bridge parity inventory (Wave 0).

Not in scope: the `websites` app internals, the retired chat-bridge service itself, and other
tenants. `early_access_request` was re-enabled 2026-12-18 for nonagentic.ai (CommonPractice only).

## System map (public hostnames and repo boundaries)

| Public hostname | Serves | Repo boundary |
|---|---|---|
| `https://nonagentic.ai` | Public homepage; loads the webchat widget (`webchat/widget.js`) | homepage site; widget asset served by agent edge |
| `https://chat.nonagentic.ai` | Webchat public API (`/api/webchat/*`), widget script, SSE and AG-UI; Helpdesk worker webhook ingress (`/api/channels/helpdesk/webhook/...`) for helpdesk-channel bindings | `nonagenticai/agent` (edge + agent platform) |
| `https://agent.nonagentic.ai` | Agent platform API and job/tenant configuration | `nonagenticai/agent` |
| `https://helpdesk.nonagentic.ai` | Frappe Helpdesk tickets and staff replies | Frappe Helpdesk (external service) |

| Repo | Owns |
|---|---|
| `nonagenticai/agent` | Webchat edge and public routes, agent platform tenant/jobs/overlays/gates, A2UI surfaces and AG-UI runs, surface templates, MCP connector routing, helpdesk worker channel binding (not used by website chat) |
| `nonagenticai/nonagenticai_mcp_server` | MCP builtin tool implementations (`crm_capture_lead`, `crm_add_note`, `crm_link_contact_company`, `crm_record_handover`, `ebook_request`, `early_access_request`; `helpdesk_create_ticket` belongs to the Helpdesk channel, not website chat) and per-caller tenant routing (`CONVEYOR_CRM_TENANTS`) |
| `nonagenticai/conveyor` | Conveyor CRM tenant/board/fields/process catalogue for the website assistant; Wave 0 inventory |
| `gitops-production` | Deployment manifests, in-cluster Frappe egress allowlist and connector wiring |

## How the waves fit together

Wave 0 sized the existing sites and chat-bridge. Wave 1 gave `agent` the public site channel: a
widget-keyed session route, streaming with replay, typed A2UI surface frames, action acceptance,
AG-UI and `surface.show` templates. Wave 2 adds Poppy 1.0 identity over the same tenant/job
resolution. Wave 3 configures the first live tenants — one website assistant per site — and wires
each to its own conveyor CRM tenant/board through the narrow MCP builtin surface (leads and
handover CRM cards; no Frappe Helpdesk ticket).

Program invariants: one dedicated tenant per site, per-service tool licence, fail-closed
per-caller routing, and no credential or private host in public documentation.

## Links

- Wave 0 inventory: `nonagenticai/conveyor`, `docs/plans/web-presence/site-parity-inventory.md`
  (issue `#2383`, PR `#2577`)
- Wave 1: [wave1-site-channel.md](wave1-site-channel.md)
- Wave 2: [wave2-poppy.md](wave2-poppy.md)
- Wave 3: [website-assistant.md](website-assistant.md)
- Operator runbook: [../../runbooks/website-assistant.md](../../runbooks/website-assistant.md)
- A2UI/AG-UI public contract: §2 of the [operator runbook](../../runbooks/website-assistant.md)

## Decision notes

- **2026-12-22 — legacy tenants archived; production placements.** The legacy NonAgentic tenant
  `abc57b6f-2ef5-4dbd-b96a-a4e4c88cc441` is archived with its `website_chat` /
  `website_chat_validator` jobs; `site_authoring` (production chat-bridge infrastructure) moved to
  the new dedicated production tenant "NonAgentic Studio". The Frappe Helpdesk webhook binding
  lives on RaiseMyTickets Demo `01a26e61-15a7-7428-9ee5-3103170ebf17`; the legacy RaiseMyTickets
  tenant `cd3c1aa9-b59c-427f-ac34-fac50b2a1aa2` is archived.
- **2026-12-15 — one tenant per site, narrow tool licence.** Each website assistant runs as its
  own dedicated agent tenant with jobs `website_chat` and `website_chat_validator`; the tenant's
  agent licence in `nonagenticai_mcp_server` admits only that site's website tools (four operations
  on nonagentic.ai including `ebook_request`; three CRM operations on raisemytickets.com and
  merqi.nl, with handovers recorded via `crm_record_handover`). Order, delivery and CRM reads
  stay denied, and care-bus is unchanged.
- **2026-12-15 — commercial vs support split.** Commercial enquiries route to `site_actions` and
  `crm_capture_lead` (conveyor CRM board), while explicit human requests and non-commercial support
  route to handover, which records a CRM card on the site's own board through
  `crm_record_handover` (`source=website_chat_handover`); no Frappe Helpdesk ticket is created.
  This split was corrected live under `#143`.
- **2026-12-15 — per-caller CRM routing is fail-closed.** `CONVEYOR_CRM_TENANTS` maps callers to
  their own board, fields and bearer; unmapped callers are unchanged; malformed configuration
  refuses startup; there is no global fallback.
- **2026-12-15 — safety gates use tenant Laya provider.** Gates are bound to the tenant Laya
  provider (`kind: laya`, model `laya-english` on all three); a job-level override can disable,
  re-rule or re-threshold any gate (including safety gates) via the job gate rule API. The
  GCREDS override `{"fire_when":"in","threshold":null,"fire_values":["yes"],"min_confidence":null,"margin":0.6}`
  is live on all three tenants and the safety gates `B1`, `B7`, `B8`, `B9`, `GEMERG`, `F3` and `F5`
  stay active.
- **Public repo hygiene.** These documents name only public hostnames and never record
  credentials, tokens, private addresses or internal-only hostnames.

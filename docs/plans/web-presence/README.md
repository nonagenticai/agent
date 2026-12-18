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
| 3 | [website-assistant.md](website-assistant.md) | agent, `nonagenticai_mcp_server`, conveyor, gitops | delivered 2026-12-14…15; CRM capture, Helpdesk handover and commercial routing verified live; safety-gate re-enable (`#144`) and migration 282 rollout (`#139`) open |

Wave 3 is the first live tenant built on the Wave 1 site channel: the public widget on
`https://nonagentic.ai` reaches the website assistant job through `chat.nonagentic.ai`.

## Scope

- Public site chat edge and A2UI surfaces: widget, session/message/stream/AG-UI routes, per-job
  surface templates (`surface.show`).
- Poppy 1.0 identity: discovery, Session verification, conversations, tasks, feedback and retention.
- The website assistant tenant: commercial lead capture into the conveyor CRM, support handover to
  Frappe Helpdesk, safety gates and typed contact-card surface.
- Conveyor authoring path and the site/chat-bridge parity inventory (Wave 0).

Not in scope: the `websites` app internals, the retired chat-bridge service itself, and other
tenants. `early_access_request` was re-enabled 2026-12-18 for nonagentic.ai (CommonPractice only).

## System map (public hostnames and repo boundaries)

| Public hostname | Serves | Repo boundary |
|---|---|---|
| `https://nonagentic.ai` | Public homepage; loads the webchat widget (`webchat/widget.js`) | homepage site; widget asset served by agent edge |
| `https://chat.nonagentic.ai` | Webchat public API (`/api/webchat/*`), widget script, SSE and AG-UI; Helpdesk webhook ingress (`/api/channels/helpdesk/webhook/...`) | `nonagenticai/agent` (edge + agent platform) |
| `https://agent.nonagentic.ai` | Agent platform API and job/tenant configuration | `nonagenticai/agent` |
| `https://helpdesk.nonagentic.ai` | Frappe Helpdesk tickets and staff replies | Frappe Helpdesk (external service) |

| Repo | Owns |
|---|---|
| `nonagenticai/agent` | Webchat edge and public routes, agent platform tenant/jobs/overlays/gates, surface templates, MCP connector routing, helpdesk channel binding |
| `nonagenticai/nonagenticai_mcp_server` | MCP builtin tool implementations (`crm_capture_lead`, `crm_add_note`, `crm_link_contact_company`, `ebook_request`, `early_access_request`, `helpdesk_create_ticket`) and per-caller tenant routing (`CONVEYOR_CRM_TENANTS`) |
| `nonagenticai/conveyor` | Conveyor CRM tenant/board/fields/process catalogue for the website assistant; Wave 0 inventory |
| `gitops-production` | Deployment manifests, in-cluster Frappe egress allowlist and connector wiring |

## How the waves fit together

Wave 0 sized the existing sites and chat-bridge. Wave 1 gave `agent` the public site channel: a
widget-keyed session route, streaming with replay, typed A2UI surface frames, action acceptance,
AG-UI and `surface.show` templates. Wave 2 adds Poppy 1.0 identity over the same tenant/job
resolution. Wave 3 configures the first live tenant — the website assistant — and wires it to the
conveyor CRM and Frappe Helpdesk through the narrow MCP builtin surface.

Program invariants: one tenant per deployment, per-service tool licence, fail-closed per-caller
routing, and no credential or private host in public documentation.

## Links

- Wave 0 inventory: `nonagenticai/conveyor`, `docs/plans/web-presence/site-parity-inventory.md`
  (issue `#2383`, PR `#2577`)
- Wave 1: [wave1-site-channel.md](wave1-site-channel.md)
- Wave 2: [wave2-poppy.md](wave2-poppy.md)
- Wave 3: [website-assistant.md](website-assistant.md)

## Decision notes

- **2026-12-15 — one tenant, one job, narrow tool licence.** The website assistant runs as tenant
  "Website Assistant" with jobs `website_chat` and `website_chat_validator`; the agent licence in
  `nonagenticai_mcp_server` admits exactly the five website tools. Order, delivery and CRM reads
  stay denied, and care-bus is unchanged.
- **2026-12-15 — commercial vs support split.** Commercial enquiries route to `site_actions` and
  `crm_capture_lead` (conveyor CRM board), while explicit human requests and non-commercial support
  route to handover (Frappe Helpdesk). This split was corrected live under `#143`.
- **2026-12-15 — per-caller CRM routing is fail-closed.** `CONVEYOR_CRM_TENANTS` maps callers to
  their own board, fields and bearer; unmapped callers are unchanged; malformed configuration
  refuses startup; there is no global fallback.
- **2026-12-15 — safety gates use tenant Laya provider.** Gates are bound to the tenant Laya
  provider; a job-level override can disable, re-rule or re-threshold any gate (including safety
  gates) via the job gate rule API. The live re-enable with a GCREDS `min_confidence: null`
  override is pending rollout under `#144`.
- **Public repo hygiene.** These documents name only public hostnames and never record
  credentials, tokens, private addresses or internal-only hostnames.

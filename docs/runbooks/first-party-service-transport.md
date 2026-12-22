# Runbook — a first-party service calling an agent job

Two transports exist. Pick one per caller; never both for the same purpose.

| Need | Transport | What it gives you |
|---|---|---|
| A service composes with a job's system prompt (composer, classifier) | **Service account on the member path** | The staff passthrough: `instructions` applied, no live release required |
| A customer-facing integration that must run the job's release and gates | **Job API key (party)** | The runtime turn; requires a live release that answers chat |

Measured 2026-12-13: a job API key against `site_authoring` answered `200` with an
empty `content` even with a live release — the runtime turn is case-managed, not a
free-form chat answer. The member path is the transport for a composer.

**Tenant placement (live 2026-12-22).** `site_authoring` is production chat-bridge
infrastructure and moved to the new dedicated production tenant "NonAgentic Studio";
the legacy NonAgentic tenant `abc57b6f-2ef5-4dbd-b96a-a4e4c88cc441` is archived. The
Frappe Helpdesk worker webhook binding lives on the RaiseMyTickets Demo tenant
`01a26e61-15a7-7428-9ee5-3103170ebf17`; the legacy RaiseMyTickets tenant
`cd3c1aa9-b59c-427f-ac34-fac50b2a1aa2` is archived.

## 1. Service account → member (the durable first-party path)

`scripts/agent-service-account.sh --client <id> --job <job> --tenant <uuid>` performs steps
1–3 idempotently and prints the caller's env block without the secret; add `--check` to
prove one non-empty `chat/completions` with the caller's own token. It reads admin and
tenant-admin credentials from the environment (see its header), never from arguments.

1. In Keycloak, create **one confidential client per consumer** in the realm the
   person tokens use (today `agent`):
   - `publicClient=false`, `serviceAccountsEnabled=true`,
     `standardFlowEnabled=false`, `directAccessGrantsEnabled=false`;
   - an audience mapper (`oidc-audience-mapper`) adding `KEYCLOAK_AUDIENCE`
     (`agent`) to the access token.
2. Read its service-account subject: `GET clients/{id}/service-account-user` in
   the admin API (or `kcadm.sh get clients/{id}/service-account-user -r agent`).
3. Add that subject as a member of the job's tenant, with the roles the caller
   needs (a chat caller needs none):
   `PUT /api/tenant/users/{sub}` as a `tenant_admin`, or the `users` row.
4. On the agent deployment, list the client id in
   `KEYCLOAK_SERVICE_CLIENT_IDS` (comma-separated). The person path then accepts
   its token: `aud` still must contain the audience, `azp` must be listed, and the
   tenant role/membership still comes from the `users` row.
5. On the caller: client-credentials token from
   `https://auth.nonagentic.ai/realms/agent/protocol/openid-connect/token`,
   then `POST <agent-api>/api/jobs/<job>/chat/completions` with
   `Authorization: Bearer <token>` and OpenAI `messages` (the first `system`
   message is the instructions the member path applies).

Prove it with one call: a `200` whose `choices[0].message.content` is non-empty.

## 2. Job API key → party (customer semantics)

Minting requires a person token holding the tenant role `integrations_manager`:

```
POST /api/jobs/<job>/api-keys
{"label": "consumer name", "expires_at": "2027-12-13T00:00:00Z"}
→ 201 {"key": {...}, "secret": "ak_…"}   # the secret is shown once
```

Store the secret in the caller's sealed secret. A key is a *party* caller: every
request is pre-checked by `job_live` (409 `job_not_live` without a live release
that compiles), and the job's `settings.caller_instructions=true` is what lets
its system message through. Revoke with `DELETE /api/jobs/<job>/api-keys/{id}`.

A machine identity for minting: a Keycloak user in the members realm, member of
the tenant with `integrations_manager`. Keycloak's `agent` client has direct
grants disabled; if a temporary password grant is used to mint, re-disable it
immediately after and revoke the user's password.

## 3. Releasing a job (only for the party path)

`POST /api/jobs/{job}/releases` (role `release_manager`) queues a cut; poll
`GET /api/jobs/{job}/releases/cuts/{id}`; `POST /api/jobs/{job}/releases/{id}/apply`
applies it. A cut refused with `bundle_incomplete` lists each blocking item; a
`route_not_ready` item means an operation has no tested prod route and the job's
required-operation set or its routes must change first. Never bypass the gate.

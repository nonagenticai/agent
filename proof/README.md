# The agent-platform proof

Two platform services, one attestation, four presentation/guard fixes:

| fix | proof |
|---|---|
| reply text keeps `[n]` markers / literal `\n` | Lean model + webchat scenario AW-1 |
| the widget does not linkify a bare host | webchat scenario AW-2 |
| `human-in-the-loop` is read as a handoff request | Lean tokenizer + AW-3, control AW-4 |
| the case verdicts table does not stack on a phone | console scenario AC-1 |

`bdd_playwright_service` is a **generator**: `run.mjs` uploads `features/*.feature`,
gets a generated playwright-bdd package, adds our features and steps (the
acceptance oracle), and runs it against the app. `lean4-prover` kernel-checks
`lean/AgentModel.lean` (the same vector corpus the Rust and web tests assert) and
must refuse `lean/NegativeControl.lean`.

## No seed content

A tenant's data lives in its own databases. Nothing here is inserted, applied or
fixtured: `provision-tenant.mjs` creates the demo tenant through the product's own
HTTP routes (early-access invite → tenant admin → job from a published template →
knowledge store + document → customer web-chat binding → release → publish), and
`journey.json` records only the ids it got back. The features carry placeholders
(`__PROOF_HOST__`, `__PROOF_EMAIL__`) that the runner fills from that journey, so no
demo content is written into the oracle either.

## What is where

```
provision-tenant.mjs             the demo tenant, through the product's routes only
features/agent-webchat.feature   AW-1..AW-4 (customer widget, no typed ids)
features/zz-agent-console.feature AC-1 (case verdicts table at 390x844)
steps/                           playwright-bdd step definitions + support.ts
lean/AgentModel.lean             scrub + tokenizer model, length lemmas, axioms audit
lean/NegativeControl.lean        must be refused
vectors/agent-vectors.json       shared with reply.rs, human.rs and the web vitest
bdd-generate.{sh,py}             generation from inside the bdd pod (trusted lane)
run.mjs                          generate (or use a package) -> run -> Lean -> ATTESTATION
forward.sh                       exposes bdd (6313), lean (8812), keycloak, licenses
```

## Run it against the deployed app

```sh
# 1. the in-cluster services on localhost (SSH tunnel + remote port-forward).
#    STRATO is the ssh target of any host that holds kubectl; STRATO_KEY is optional.
export STRATO=<user>@<cluster-host>
proof/forward.sh &            # leave it running

# 2. the demo tenant, through the product
export AGENT_API=https://agent.nonagentic.ai AGENT_EDGE=https://chat.nonagentic.ai
export PROOF_SA_TOKEN=…       # fr-test's bearer (super_admin), captured by its PKCE login
export PROOF_ADMIN_EMAIL=fr-test@nonagentic.ai
node proof/provision-tenant.mjs

# 3. the proof
export LEAN_TOKEN=…           # a licence token lean4-prover accepts (60 min is enough)
export PROOF_ADMIN_EMAIL=… PROOF_ADMIN_PASSWORD=…   # for the console scenario's real login
export AGENT_URL=https://agent.nonagentic.ai
node proof/run.mjs
```

The customer scenarios need **no login at all**: they open the binding's hosted demo
page (`<edge>/webchat/demo?key=<widget_key>`), which is the panel's "Try it". No typed
lookup key ever reaches the customer (owner KYC ruling 2026-10-26).

BDD generation runs from inside the bdd pod (`bdd-generate.sh`, trusted lane), so no
BDD licence token is needed: it requires `BDD_TRUSTED_TENANT` and `BDD_SERVICE_URL`
(the service's in-cluster URL). `run.mjs` takes the HTTP path only when `BDD_URL` and
`BDD_TENANT` are set and `BDD_PACKAGE_ZIP` is not.

## Run it locally (deterministic)

The local stack runs the real binaries with a scripted LLM that cites every answer
with `[n]`, which is where a marker-bearing answer can be produced on demand:

```sh
scripts/local/platform-stack.sh up --bin <frozen bin dir>
scripts/local/platform-stack.sh smoke             # authors the platform via product routes only
IDP=fake IDP_URL=http://127.0.0.1:9452 \
  AGENT_API=http://127.0.0.1:8198 AGENT_EDGE=http://localhost:8199 \
  node proof/provision-tenant.mjs
AGENT_URL=http://127.0.0.1:3100 LEAN_URL=http://127.0.0.1:8812 node proof/run.mjs
```

## Reading the result

One stdout line, `ATTESTATION <json>` (schema `agent-proof/1`), and the same JSON in
`target/proof/attestation.json`. Exit 0 = every gate passed, 1 = a gating failure,
2 = the runner crashed. The gates are:

- every acceptance scenario present and green (AW-1..4, AC-1 — or AC-1 recorded as
  `not_covered` when `PROOF_SKIP_CONSOLE=1` and the demo job has no gate verdict);
- every captured webchat answer free of `[n]` markers and literal `\n`/`\r`, within
  the latency budget (120 s);
- the service generated ≥ 1 feature from the uploaded Gherkin;
- the Lean model `valid`, no `sorry`/`admit` token, and every `#print axioms` line
  free of `sorryAx` and non-core axioms;
- `NegativeControl.lean` **refused** (a `valid: true` is a failed run).

## Environment facts

- **Nothing has a VirtualService.** Neither bdd-playwright nor lean4-prover is
  routable from the tailnet, and `lean4-prover`'s AuthorizationPolicy admits only
  a fixed list of namespaces (plus its own and the gateway) — this app's is not on
  it. So the harness runs from this Mac through `forward.sh` (bdd 6313, lean 8812,
  keycloak 18080, licenses 18544), never as an in-cluster Job.
- **Generation is URL-driven.** The gherkin-upload path has no captured page and the
  service refuses ("grounded QA needs at least one captured page"), so generation
  crawls `BDD_GEN_URL` (default `https://agent.nonagentic.ai`) and the proof overlays
  its own feature + steps, which are the oracle.
- **The console scenario needs a real login on Keycloak.** The app keeps its tokens in
  `sessionStorage`, which a Playwright `storageState` cannot carry, so the step drives
  the real form (`PROOF_ADMIN_EMAIL`, `PROOF_ADMIN_PASSWORD`). On the fake IdP it uses
  the cookies instead.
- **Lean auth.** `Authorization: Bearer <licence token>`. Either pass a pre-minted
  `LEAN_TOKEN`, or set `CLIENT_ID`/`CLIENT_SECRET_FILE`/`MINT_TENANT`/`MINT_APP`/
  `MINT_BUNDLE` (plus `KEYCLOAK_TOKEN_URL` and `LICENSES_URL`); no tenant, client or
  bundle id is written into this repository.
- The generated package pins its own `@playwright/test` and installs that version's
  Chromium into `target/proof/browsers`. Browser work holds the machine-wide lease.

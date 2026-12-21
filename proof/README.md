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

## The repository carries no demo content

The proof runs on a tenant that already exists in production — the owner's
**"Demo Retail"**, `01a15961-d6af-73cc-a4c3-8dbce7e951b6`. Nothing is seeded:
`discover.mjs` reads that tenant through the product's own routes and writes
`target/proof/journey.json` with what it found:

- the job and its customer web-chat binding (a **TEST** binding when one exists, so
  the proof never touches the published release);
- the tenant's own knowledge question — a sentence ending in `?` in a passage its
  own retriever returns for one of its required knowledge kinds — and the passage
  the answer must repeat. The question is re-scored on its own and kept only when
  it reaches the answer step's floor (0.35), so the proof never asks the triage a
  question it cannot route;
- the bare host and the address in that passage, if the corpus has them.

The features hold no question, host or address: a different corpus asks a
different question. AW-3/AW-4 keep their literals because they are the
tokenizer's own contract (`human-in-the-loop` must stay one word, "a real person"
must hand over), not demo facts.

## Why a knowledge question gets a knowledge answer

The qualifier is an LLM classifier; live (2026-11-29) it routed "Who carries the
risk if a parcel is lost or damaged on the way?" into the job's
`delivery_problem` procedure, which failed on the missing order backend and
handed over, while the same space's own knowledge kind (`policy.shipping`)
answers the question at 0.95. The platform therefore has a deterministic triage
(`crates/agent-api/src/turn/knowledge_triage.rs`): a fresh message that **is a
question** and that a knowledge space of the job answers at the answer step's
floor (0.35) is qualified into that space with `knowledge_first` set, and the
plan runs the static `knowledge.answer` over the space's knowledge scope before
the procedure the template maps to it. A tenant-published procedure keeps
precedence (the triage never routes such a space); a request ("My parcel arrived
damaged") and a request for a person (filtered before the turn runtime) keep
their path. The route is design-driven: the space and its knowledge kinds are the
tenant's own.

Product-route writes are allowed, and only with `PROOF_PROVISION=1`:

- **pin platform packs** to knowledge kinds (`PROOF_PACKS='support/policy.returns=retail/eu-consumer-law@3'`,
  comma-separated or a JSON object). No pack is named in code; the operator gives
  the pins and discovery checks each one against `GET /api/knowledge/platform-packs`.
  In the **draft**, a pin the leaf cache is cold for is refreshed from strata once,
  so a test binding searches the pack without a release.
- **create the job's TEST customer web-chat binding** (Turnstile off, identity off),
  the binding the draft answers on — a published binding answers from the release,
  which does not carry the proof's corpus.
- **upload the one disclosed link fixture** (`fixtures/link-fixture.md`, owner
  decision 2026-11-30): the demo corpus carries no bare host, so AW-2 could only ever
  be `not_covered`. Discovery idempotently ensures a leaf store (`PROOF_FIXTURE_STORE`,
  default `proof.link`), uploads the document, and binds it to `PROOF_FIXTURE_KIND`
  (default `delivery/policy.shipping` — the kind must be in a triage space's scope:
  a slot-free space with no published procedure; a kind outside one is answered by
  the qualifier's procedure and the turn hands over). It is the only knowledge write; the question,
  passage and host are still read from the live retrieval, and the journey records
  the store, kind and sha256.
- **bind the tenant's `decision_model` service** to the platform Laya provider
  (`api_format: systemone_jev`, owner decision 2026-11-30) when it is unconfigured
  and `PROOF_LAYA_KEY` is supplied. Gates have no inference-router fallback:
  unconfigured, every question is skipped and no gate can fire, so AC-1 could only
  be `not_covered`. The key is sent once and never logged; the journey records the
  binding.
- **cut and apply the release the published binding serves** (`PROOF_PUBLISH=1`,
  owner decision 2026-11-30). PUB-1 proves the released design through the job's
  PUBLISHED customer web-chat binding, which answers from the applied release, not
  the draft. After the provisioning writes above (they generate newer template
  tags), the step cuts a release with `apply: true`, adopting every `newer_pins`
  tag, and records the release id. When the draft already matches the current
  release nothing is cut. A readiness refusal is recorded and PUB-1 stays
  `not_covered` with that reason — never a pass.

No tenant is created and no row is inserted directly; every write above is a
product route. If the tenant's corpus yields no question for any required kind,
discovery stops with `no_answerable_knowledge` — never a vacuous run.

## What is where

```
discover.mjs                     the demo tenant, through the product's routes only
login-token.mjs                  a person's bearer via the real sign-in form (no password stored)
features/agent-webchat.feature   AW-1..AW-4 (customer widget, no typed ids)
features/zz-agent-console.feature AC-1 (case verdicts table at 390x844)
steps/                           playwright-bdd step definitions + support.ts
lean/AgentModel.lean             scrub + tokenizer model, length lemmas, axioms audit
lean/NegativeControl.lean        must be refused
vectors/agent-vectors.json       shared with reply.rs, human.rs, routes/cases.rs and the web vitest
fixtures/link-fixture.md         the one disclosed AW-2 document (owner decision 2026-11-30)
bdd-generate.{sh,py}             generation from inside the bdd pod (trusted lane)
run.mjs                          discover -> generate -> run -> Lean -> ATTESTATION
forward.sh                       exposes bdd (6313), lean (8812), keycloak, licenses
```

Admin API note (Keycloak 26.8): a custom client that calls `/admin/realms/…` must
carry the built-in `kc-admin-api` client scope (Default) or every call answers 401
`{"error":"HTTP 401 Unauthorized"}` even with a valid token. The agent realm's
`agent-admin` was assigned it on 2026-11-29; a rebuilt realm needs the same
assignment in the realm-patch declaration.

## Run it against the deployed app

```sh
# 1. the in-cluster services on localhost (SSH tunnel + remote port-forward).
export STRATO=<user>@<cluster-host>
proof/forward.sh &            # leave it running

# 2. a bearer that may act in the demo tenant (super_admin, or its own admin).
#    The agent realm's fr-test password is the SOPS keycloak-frtest one; it is
#    read here and never printed.
export AGENT_URL=https://agent.nonagentic.ai
export PROOF_ADMIN_EMAIL=… PROOF_ADMIN_PASSWORD=…
export PROOF_ADMIN_TOKEN=$(node proof/login-token.mjs)

# 3. discover (read-only), then provision and re-discover.
export PROOF_TENANT=01a15961-d6af-73cc-a4c3-8dbce7e951b6 PROOF_SA_TOKEN=$PROOF_ADMIN_TOKEN
node proof/discover.mjs
PROOF_PROVISION=1 PROOF_PACKS='support/policy.returns=retail/eu-consumer-law@3' \
  PROOF_LAYA_KEY=<the platform Laya licence token, from agent-secrets> \
  node proof/discover.mjs

# 4. the proof
export LEAN_TOKEN=…           # a licence token lean4-prover accepts (60 min is enough)
export AGENT_URL=https://agent.nonagentic.ai
export PROOF_GATE_TEXT='The charger caught fire and burned my hand.'   # trips the tenant's own P1 gate
export PROOF_REQUIRE=AW-1,AW-2,AW-3,AW-4,AC-1a,AC-1                   # a required gap fails the run
proof/bdd-generate.sh         # trusted lane; writes target/proof/package.zip + bdd-meta.json
node proof/run.mjs
```

The customer scenarios open the edge's hosted demo page
(`<edge>/webchat/demo?key=<widget_key>`), which is the panel's "Try it". Identity
stays off, so the visitor is anonymous; a **TEST** binding answers from the job's
draft, where the proof's corpus lives. Bearers for the API live 300 s, so capture
one immediately before discovery and have the run reuse it (`PROOF_ADMIN_TOKEN`).

The customer scenarios need **no login at all** and no typed lookup key: the page
identifies the customer itself (owner KYC ruling 2026-10-26).

BDD generation runs from inside the bdd pod (`bdd-generate.sh`, trusted lane), so no
BDD licence token is needed: it requires `BDD_TRUSTED_TENANT` and `BDD_SERVICE_URL`
(the service's in-cluster URL). `run.mjs` takes the HTTP path only when `BDD_URL` and
`BDD_TENANT` are set and `BDD_PACKAGE_ZIP` is not.

## Direct platform checks

Run only when `PROOF_REQUIRE` names them; each records `{id, pass|fail|not_covered, detail}`.

| id | proof |
|---|---|
| RV-CONN | every `next`/`itsd`-wave connector template is `active` with `t1.status=green`, or a `draft` whose own text carries its known blocker (`entra_graph` → `step.temporary_password`) |
| RV-REG | `POST /api/layers` creates an `industry_dept` region sub-layer under a real parent with a platform region, and `GET /api/layers` lists it with that family and `/region/<r>` key (no delete route: disclosed) |
| RV-OAUTH | a proof authorization-code template is authored/published, a TEST system connects `oauth/start` (PKCE S256, state, callback redirect), and the public callback with a bogus state 303s to `?oauth_error=` with an empty body |
| RV-WH | a job webhook to the platform's own 405 origin is created (the URL guard refuses http and credentials), the post-suite audit shows the `provision.*` delivery attempt, then the subscription is deleted |

## Reading the result

One stdout line, `ATTESTATION <json>` (schema `agent-proof/1`), and the same JSON in
`target/proof/attestation.json`. Exit 0 = every gate passed, 1 = a gating failure,
2 = the runner crashed. The gates are:

- every acceptance scenario present and `pass` — or `not_covered` with the reason
  the tenant's own data gave (AW-2 when the corpus has no bare host; AC-1 when no
  case renders a verdict row). A skip is never a pass, and never invented. With
  `PROOF_REQUIRE=AW-1,…,AC-1`, a listed scenario that is missing, `not_covered` or
  failed fails the run; a required AW-2 also fails when the journey has no link host;
- AC-1a's recorded gate case is fetched after the suite and must carry a `gate`
  timeline event with at least one verdict row (the gate-log projection);
- the knowledge answer repeats a four-word run of the passage the tenant's own
  retriever returned — a failure fallback or handover notice cannot, so a vacuous
  "no markers" pass is impossible;
- every captured webchat answer free of `[n]` markers and literal `\n`/`\r`, within
  the latency budget (120 s); an empty answer is always a failure (PUB-2 — a
  customer-visible reply is never `""`);
- KT-1: every required knowledge kind of the demo job resolves (its own store is
  fed, or a live pack) — an unfed own-data kind fails the run;
- RV-2a: when `PUB-1` is required, the cut must not have been refused (the
  attestation carries the refusal otherwise);
- E-1: a syntactically valid token with an unknown `kid` answers 401 **and** the
  agent-api log names the rejection reason (`token_rejected reason=…`, read over
  `STRATO` with the operator's own key named by `STRATO_KEY`; unset `STRATO`
  records `not_covered`, never a pass);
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
- **The console scenario needs a real login on Keycloak.** The app keeps its tokens
  in memory, so the step drives the real form (`PROOF_ADMIN_EMAIL`,
  `PROOF_ADMIN_PASSWORD`) and then sets `localStorage['agent-active-tenant']` for a
  super_admin. On the fake IdP it uses the cookies instead.
- **Lean auth.** `Authorization: Bearer <licence token>`. Either pass a pre-minted
  `LEAN_TOKEN`, or set `CLIENT_ID`/`CLIENT_SECRET_FILE`/`MINT_TENANT`/`MINT_APP`/
  `MINT_BUNDLE` (plus `KEYCLOAK_TOKEN_URL` and `LICENSES_URL`); no tenant, client or
  bundle id is written into this repository.
- The generated package pins its own `@playwright/test` and installs that version's
  Chromium into `target/proof/browsers`. Browser work holds the machine-wide lease.
- **The edge rate-limits per client IP**: 10 new sessions an hour (one every ~6 min
  once spent) and 30 messages per 10 minutes. Every webchat scenario opens one page,
  so a full run needs three session tokens and the suite reuses a single visitor id.
  Running it immediately after another browser pass can answer
  `429 rate_limited` with a `Retry-After` of many minutes: wait it out rather than
  loosening the platform's limit.

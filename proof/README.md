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
acceptance oracle), and runs it against the real local platform stack.
`lean4-prover` kernel-checks `lean/AgentModel.lean` (the same vector corpus the
Rust and web tests assert) and must refuse `lean/NegativeControl.lean`.

This mirrors the care-bus proof (`care-bus-agents/proof/` on `main`, PR #62).

## What is where

```
features/agent-webchat.feature   AW-1..AW-4 (customer widget, no typed ids)
features/agent-console.feature   AC-1 (case verdicts table at 390x844)
steps/                           playwright-bdd step definitions + support.ts
lean/AgentModel.lean             scrub + tokenizer model, length lemmas, axioms audit
lean/NegativeControl.lean        must be refused
vectors/agent-vectors.json       shared with reply.rs, human.rs and the web vitest
setup.mjs                        seeds the linkifier sentence + a gate case_event fixture
bdd-generate.{sh,py}             generation from inside the bdd pod (trusted lane)
run.mjs                          generate (or use a package) -> run -> Lean -> ATTESTATION
run-local.sh                     stack + smoke + setup + the whole runner
forward.sh                       exposes bdd (6313), lean (8812), keycloak, licenses
```

## Run it (m4, pre-merge)

```sh
# 1. fixed binaries (local compilation is retired outside this guard)
~/.claude/scripts/cargo-guard.py build --workspace --locked

# 2. the in-cluster services on localhost (SSH tunnel + remote port-forward).
#    BDD generation runs INSIDE the bdd pod, so no BDD licence token is needed.
proof/forward.sh &            # leave it running

# 3. the Lean token minter (env only; never written to a tracked file)
export CLIENT_SECRET_FILE=/path/to/care-bus-bundle-minter-secret
export MINT_TENANT=0195f48b-d000-7000-8000-000000000099   # defaults; override if re-minted
export MINT_APP=strata_rag MINT_BUNDLE=care-bus

# 4. the proof
proof/run-local.sh --bin target/claude/debug            # reuse the last journey
proof/run-local.sh --bin target/claude/debug --fresh    # rebuild the journey first
```

`run-local.sh` boots the e2e instance (`PORT_BASE=200`, databases `*_e2e`), runs
the platform-stack smoke, seeds the proof passage, generates the BDD package
in-cluster, and runs `run.mjs` under the machine-wide browser lease. Stop the
instance afterwards with:

```sh
PORT_BASE=200 PS_DB_SUFFIX=_e2e PS_LOCAL_DIR=target/local/platform-stack-e2e \
  scripts/local/platform-stack.sh down
```

## Reading the result

One stdout line, `ATTESTATION <json>` (schema `agent-proof/1`), and the same
JSON in `target/proof/attestation.json`. Exit 0 = every gate passed, 1 = a
gating failure, 2 = the runner crashed. The gates are:

- every acceptance scenario present and green (AW-1..4, AC-1);
- every captured webchat answer free of `[n]` markers and literal `\n`/`\r`,
  within the latency budget (120 s);
- the service generated ≥ 1 feature from the uploaded Gherkin;
- the Lean model `valid`, no `sorry`/`admit` token, and every `#print axioms`
  line free of `sorryAx` and non-core axioms;
- `NegativeControl.lean` **refused** (a `valid: true` is a failed run).

## Environment facts

- **BDD auth.** The API port accepts a bare `X-Tenant-Id` only from
  `TRUSTED_CIDRS` (10.42.0.0/16). A `kubectl port-forward` arrives as 127.0.0.1
  and is refused with 401 (measured). `bdd-generate.sh` therefore runs the
  upload/create/poll/download inside the bdd pod and calls the service's
  ClusterIP, where the source is the pod's own 10.42.x address. The alternative
  (HTTP mode) is `BDD_URL` + `BDD_TENANT` with a `bdd_playwright` licence token;
  the runner takes that path when `BDD_PACKAGE_ZIP` is unset and `BDD_URL` is set.
- **Generation is URL-driven.** The gherkin-upload path has no captured page and
  the service refuses ("grounded QA needs at least one captured page"). Like the
  care-bus proof, generation crawls `BDD_GEN_URL` (default
  `https://agent.nonagentic.ai`) and the proof overlays its own feature + steps,
  which are the oracle.
- **The widget scenarios are anonymous.** They open the binding's hosted demo
  page (`<edge>/webchat/demo?key=<widget_key>`) — the panel's "Try it". The
  console's "Try as this customer" form exists only on a TEST binding, and the
  smoke publishes its binding, so the proof takes the customer path directly.
  No typed lookup key reaches the customer (owner KYC ruling 2026-10-26).
- **All five chats come from 127.0.0.1.** `setup.mjs` raises the binding's durable
  limits through the product API (the default is 10 new sessions per IP per
  hour), and `--fresh` restarts the stack, which resets the edge's hard-coded
  in-process visitor bucket. Re-run with `--fresh` (or an hour later).
- **The console fixture is one `case_event` row.** This stack runs with the Laya
  gates skipped, so no runtime case renders a verdicts table; `setup.mjs`
  inserts the exact gate body the runtime writes on the newest case (the e2e
  database is disposable, and `case_event` is append-only).
- **Lean auth.** `Authorization: Bearer <minted bundle token>`, minted exactly as
  the care-bus proof does (Keycloak `client_credentials`, then
  `LICENSES_URL/internal/tenants/{t}/bundle-token`).
- Neither service has a VirtualService and strato's firewall does not admit
  their ports from the tailnet, so `forward.sh` is an SSH local-forward to a
  remote `kubectl port-forward` (bdd 6313, lean 8812, keycloak 18080, licenses
  18544). This harness runs from this Mac, not as a Job.
- The generated package pins its own `@playwright/test` and installs that
  version's Chromium into `target/proof/browsers`; the browser lease is held by
  `run-local.sh`, not by the package.

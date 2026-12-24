# Vendored: the official Poppy Company validator

`validate/` and `schemas/` are copied from
[personal-agent-protocol/personal-agent-protocol](https://github.com/personal-agent-protocol/personal-agent-protocol),
`kit/company/validate/` (without its `test/` folder) and `kit/company/schemas/`, at commit
**`589743afa56ee02bea71d1509c29b0b4ca5b3e50`** (the 1.0 validator). Licensed Apache-2.0 — see
`LICENSE` in this folder.

That SHA is the **base commit**, not an unchanged copy. One deliberate local security patch and
its test differ from it:

- **`validate/redact.ts` — linear form-body scanner (CodeQL `js/redos`, alert 105).** Upstream's
  form-body detection was a regex with overlapping quantifiers,
  `^[A-Za-z0-9_.~%+-]+=[^\s]*(&[A-Za-z0-9_.~%+-]+=[^\s]*)*$`, which backtracked exponentially on
  long `&`/`=` input (a 100,002-character candidate took over 5 s). `isFormBody()` now performs the
  same check in a single linear pass: find the first `=`, require every character before it to be
  a form parameter-name character (`[A-Za-z0-9_.~%+-]`), and reject whitespace after it. The
  accepted inputs and `redactBody`/`redactForm` behaviour are unchanged.
- **`validate/redact.test.ts` — locally added.** `node:test` coverage for form redaction
  (`code` and `access_token` parameters), non-form text redaction (plain text, an invalid-JSON
  string, and a JWT), and the adversarial linear-time case (the 100,002-character candidate
  `"%=&%=".repeat(20000) + " x"`, under 2 s). It has no valid-JSON body assertion. CI runs it in
  the `web` job of `.github/workflows/ci-public.yml`:
  `node --test crates/agent-api/tests/poppy-kit/validate/redact.test.ts` from the repo root.

Everything else in `validate/` and `schemas/` is unchanged. Do not edit those files. To update,
re-copy from a newer commit, re-apply the `redact.ts` patch (the patch is meant to go upstream),
keep `redact.test.ts`, and change the SHA above.

How it is used:

- **CI (offline):** the only automated use is the `redact.test.ts` step described above. No
  committed test runs `validate/index.ts check --file` (the kit's offline mode) or checks the
  generated `poppy.json` and OAuth metadata against `schemas/`; those checks are not wired into CI.
- **Local (live, manual):** `crates/agent-api/tests/poppy-kit/run-local.ts` starts the built
  `agent-api` binary (`SERVICE_CMD`, default `target/debug/agent-api`) behind a TLS proxy on `:443`
  for `https://poppy.localhost` (self-signed certificate, trusted through `NODE_EXTRA_CA_CERTS`),
  serves the kit's test identity (`<workdir>/.poppy`) at `/kit-agent/`, and runs `keygen` (if
  needed), `survey`, and `check --milestone foundation|interfaces`. There is no conversation
  driver; the validator's own milestones are the check. Needs a test Postgres in `DATABASE_URL`
  (and Redis in `REDIS_URL`, default `redis://127.0.0.1:6379`).

  ```bash
  W=$(mktemp -d)
  DATABASE_URL=postgres://test:test@127.0.0.1:55432/chat_bridge_test \
    bun crates/agent-api/tests/poppy-kit/run-local.ts $W   # optional 2nd arg: foundation | interfaces
  ```

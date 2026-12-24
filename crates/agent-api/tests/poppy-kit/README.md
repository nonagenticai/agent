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
  long `&`/`=` input (a 200k-character candidate took over 5 s). `isFormBody()` now performs the
  same check in a single linear pass: find the first `=`, require every character before it to be
  a form parameter-name character (`[A-Za-z0-9_.~%+-]`), and reject whitespace after it. The
  accepted inputs and `redactBody`/`redactForm` behaviour are unchanged.
- **`validate/redact.test.ts` — locally added.** `node:test` coverage for form/JSON/text
  redaction and the adversarial linear-time case (200k characters, < 2 s). CI runs it in the `web`
  job of `.github/workflows/ci-public.yml`:
  `node --test crates/agent-api/tests/poppy-kit/validate/redact.test.ts` from the repo root.

Everything else in `validate/` and `schemas/` is unchanged. Do not edit those files. To update,
re-copy from a newer commit, re-apply the `redact.ts` patch (the patch is meant to go upstream),
keep `redact.test.ts`, and change the SHA above.

How it is used:

- **CI (offline):** `tests/poppy-kit-offline.test.ts` runs `validate/index.ts check --file` on the
  generated `poppy.json` (with a negative control), and checks the OAuth metadata and the committed
  test-agent document against `schemas/`.
- **Local (live, manual):** `tests/poppy-kit/run-local.ts` starts chat-bridge with
  `PUBLIC_BASE_URL=https://poppy.localhost`, a TLS stand-in on `:443` (self-signed, trusted through
  `NODE_EXTRA_CA_CERTS`), a stub inference-router, and runs `survey`, `keygen` and
  `check --milestone foundation|interfaces`. It then drives a real conversation through
  `scripts/poppy-client.ts` with the kit's own test identity (`<workdir>/.poppy`).
  Needs a test Postgres in `DATABASE_URL`.

  ```bash
  W=$(mktemp -d)
  DATABASE_URL=postgres://test:test@127.0.0.1:55432/chat_bridge_test \
    bun tests/poppy-kit/run-local.ts $W            # optional 2nd arg: foundation | interfaces
  ```

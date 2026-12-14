# Vendored: the official Poppy Company validator

`validate/` and `schemas/` are copied unchanged from
[personal-agent-protocol/personal-agent-protocol](https://github.com/personal-agent-protocol/personal-agent-protocol),
`kit/company/validate/` (without its `test/` folder) and `kit/company/schemas/`, at commit
**`589743afa56ee02bea71d1509c29b0b4ca5b3e50`** (the 1.0 validator). Licensed Apache-2.0 — see
`LICENSE` in this folder. Do not edit these files; to update, re-copy from a newer commit and
change the SHA above.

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

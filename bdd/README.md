# Chat BDD scenarios, manifest and receipt

This directory holds the executable acceptance record for the chat (website assistant, public site
channel, Poppy, job-authoring assistant, #313, #314) stories:

- **`chat.feature`** — one Gherkin document consolidating every chat scenario, with the exact
  `@verify=<id>` tag and scenario text copied from its source document or issue (`CHAT-SILENT-1` is
  written from its tests). Each scenario also carries a status tag (below). The origin of each
  block is named in the feature header.
- **`chat-manifest.json`** — the scenario → test manifest. One entry per `@verify` id:
  `{id, status, tests: [{file, test}], notes}`. `file` is repo-relative; `test` is the Rust `fn`
  name (module path prefix omitted) or the vitest title string. `notes` says what is proven and
  what is not.
- **`crates/agent-api/tests/bdd_manifest.rs`** — the validator (runs in the `all` test binary, no
  database). It asserts: every `@verify=<id>` in the feature has exactly one manifest entry and
  vice versa; the feature status tag matches the manifest `status`; every `covered` / `partial`
  entry names at least one test whose `fn <name>` exists in the named file with a test attribute
  nearby (or the vitest title in a `.test.ts` file); a `live-measurement` / `external` /
  `unimplemented` entry claims no test. All gaps are listed together on failure.
- **`scripts/ci/bdd-receipt.py`** — the receipt generator (Python 3 stdlib only). Given a CI job
  log and the manifest it reports, per scenario, which named tests ran (`... ok` / `... FAILED`
  lines, module-path prefixes tolerated; vitest `✓` lines matched on the title) and the status
  `passed` / `failed` / `missing` at that log. It never invents a pass.

## Status tags

| tag | meaning |
|---|---|
| `@covered` | a named test in this repo exercises the scenario's outcome |
| `@partial` | the repo proves part; the rest is live-tenant config, a prompt, or a sibling service |
| `@live-measurement` | measured on the deployed estate (issues #270, #272, #275, #289, #294, #295 and the WSA live items); not reproducible as a repo test |
| `@external` | verified outside this repo (Conveyor, the MCP server) |
| `@unimplemented` | accepted with no code or test: the Wave-1 A4 `site-voice-bargein` |

Only `@covered` and `@partial` entries name tests. Live/external/unimplemented entries name none
and the validator enforces that.

## Running it

Validate the manifest (same checks as the Rust test):

```bash
python3 scripts/ci/bdd-receipt.py --self-check
```

In CI the validation is `cargo test -p agent-api --test all bdd_manifest::` (part of the `rust`
job).

Build a receipt from a CI job log:

```bash
gh run view <run-id> --job <job-id> --log > rust-job.log
python3 scripts/ci/bdd-receipt.py --log rust-job.log \
    --run-id <run-id> --job-id <job-id> --head-sha <sha> --out bdd/receipt.json
```

Exit code 0 means every `covered`/`partial` scenario's named tests appear as `ok` in that log;
1 means at least one is `failed` or `missing` (or `--self-check` found a gap); 2 is usage.
`--log -` reads from stdin; `--log` may be repeated (for example the Rust job log plus the web
job log for the two widget scenarios). `--allow-missing` exits 0 with missing tests still reported
as `missing` — use it only for a log that predates the manifest's tests, and label the output as a
demonstration.

A scenario is only proven when its receipt is built from a CI job log at the commit under test;
the receipt carries the run id, job id and head SHA it was given.

## Source documents

- `docs/plans/web-presence/website-assistant.md` — `WSA-*` (11)
- `docs/plans/web-presence/wave1-site-channel.md` — `site-*`, `surface-*` (19)
- `docs/plans/web-presence/wave2-poppy.md` — `poppy-*` (18)
- `docs/plans/job-authoring-assistant/DESIGN.md` — `ja-*` (12)
- issues #313 (`KNOW-*`, 10) and #314 (`CHAT-*`, 25)
- `CHAT-SILENT-1` — written from the existing tests it names, not copied from a document or issue
- issues #270, #272, #275, #289, #294, #295 — the seven `@live-measurement` gate/site criteria

Scenarios from other closed chat issues (for example the rest of #270/#272/#275/#289/#294/#295)
are tracked in those issues' own Definition-of-Done tables and are not duplicated here.

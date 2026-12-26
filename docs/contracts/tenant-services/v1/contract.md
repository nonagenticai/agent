# Tenant services contract v1

Authority for catalogue keys, formats, fields, settings, probes, DTOs and destination-policy
vectors. `catalogue.json` and `destination-policy.json` are the machine-readable contract.

## BYO rule
Every canonical service is BYO. There is no platform model fallback, no environment default for
model services, and no `byo_mode`, `local_allowed` or `platform_only` switch. A missing model row
is the typed state `unconfigured`. A missing `strata_rag` or `strata_ingest` override row uses the
deployment's `standard_dependency`. Strata overrides are optional base/token pairs.

Canonical keys, in catalogue order: `llm_small`, `llm_medium`, `llm_large`, `gate_judge`, `decision_model`,
`embedding`, `reranker`, `vlm`, `ocr`, `asr`, `tts`, `image_gen`, `video_gen`, `unlimited_svg`,
`jeveration`, `docling`, `media_discovery`, `strata_rag`, `strata_ingest`.

LLM tiers are independent registrations: each has its own `provider`, `api_format`,
`destination_url`, `model` and `token`. `decision_model` is provider-neutral; `systemone_jev` is a
format (`POST {base}/v1/systemone`, Bearer, default model `jev-latest`). Chat decision formats
render state+question+criteria to strict JSON and parse the verdict. An outage stays an outage and
is never converted to a reject verdict.


Token scope: a tenant override destination URL must be paired with a tenant token; the deployment/minted bundle token is sent only to the deployment standard-dependency URL. A token-only override uses the deployment URL. Never send platform-minted credentials to a tenant-chosen host.

## DTO JSON shapes
Write body (conveyor `set` body; HTTP `PUT /api/services/{service}`):
```json
{
  "destination_url": "https://provider.example/v1",
  "provider": "acme",
  "api_format": "openai_chat",
  "model": "model-name",
  "token": "write-only-secret",
  "clear_token": false,
  "settings": {"dimensions": 1024}
}
```
Unknown fields are refused. Per-service `required_fields`, `optional_fields`, `settings_schema`,
`closed_field_values` and `formats` in `catalogue.json` are the validation authority. `settings`
is closed (`additional_properties: false`). `model` defaults to `jev-latest` for
`decision_model` + `systemone_jev` when omitted/blank. For strata a PUT must carry at least one
non-blank `destination_url` or a `token`; a token-only PUT (or one whose `destination_url` is
blank/null) clears a stored `destination_url` so the deployment URL is used; blank/null
`destination_url` alone does not satisfy `required_any_of`; DELETE removes the override and
restores `standard_dependency`.

Read object (`GET /api/services/{service}`, each `GET /api/services` array item, write/delete reply):
```json
{
  "service": "llm_medium",
  "source": "tenant",
  "destination_url": "https://provider.example/v1",
  "provider": "acme",
  "api_format": "openai_chat",
  "model": "model-name",
  "token_present": true,
  "settings": {}
}
```
`source` is `tenant`, `standard_dependency` (strata only) or `unconfigured`. List shape:
`{"services":[ServiceView, ...]}` in catalogue order. No response has a token field.

Test body (`POST /api/services/{service}/test`, conveyor `service_endpoint.test` body):
```json
{
  "destination_url": "https://draft.example/v1",
  "token": "draft-secret",
  "provider": "acme",
  "api_format": "openai_chat",
  "model": "model-name",
  "settings": {}
}
```
Every test field is an optional draft override; omitted fields use the stored registration. Draft
values are never persisted or echoed: a draft token is never returned, and a probe reports the
stored destination (or null when there is no stored row) instead of a draft destination. Probe
result:
```json
{
  "service": "llm_medium",
  "source": "tenant",
  "destination_url": "https://provider.example/v1",
  "state": "reachable",
  "http_status": 200,
  "status_class": "2xx",
  "latency_ms": 42,
  "detail": null
}
```
Probe `source` adds `draft` when any draft field was supplied. Probe states: `reachable` (2xx),
`unauthorized` (401/403), `unexpected_status` (other status, including unfollowed 3xx),
`unreachable` (DNS/connect/TLS/timeout), `destination_not_allowed` (policy refusal), `unconfigured`.

Errors on `/api/services*` — including unmatched paths (404) and wrong methods (405) — are RFC 9457
problem details with content type `application/problem+json`:
`{"type":"<code>","title":"<HTTP status reason>","status":422,"detail":"<message>","errors":[{"field":"...","code":"...","detail":"..."}]}`.
`type` carries the contract code below, `detail` the human message, and `errors[].code` the field
code; `errors`, `instance` and `request_id` are optional (`instance`/`request_id` may be null).
Codes: `unknown_service`, `missing_required_field`, `token_required`, `invalid_field`,
`invalid_format`, `unknown_setting`, `invalid_setting`, `clear_token_conflict`,
`destination_not_allowed`, `unconfigured` (503 on invocation), `forbidden`. A 405 carries the
HTTP-required `Allow` header naming the path's methods.

## Token semantics
`token` is write-only: no read, probe, log or event carries it; reads expose `token_present`.
Omitted, `null` or blank `token` preserves the stored token. `clear_token: true` deletes it and
cannot be combined with a non-blank `token`. When `token` is in `required_fields`, a first save
must supply a non-blank token; later blank/omitted saves preserve it. Slot sync uses field name
`api_key`; omitting `api_key` keeps the slot's stored secret.

## Probe mapping
Probe is `GET` with no redirect following and the format's token header when a token exists.
Base URL path rule: append the format path to `destination_url` after trimming a trailing `/`. If the base already ends with the path's first segment (for example `/v1` for `/v1/chat/completions`, `/v1beta` for Google, or `/api` for inference_router), do not repeat that segment. A query string on `destination_url` (`?api-version=...`) is allowed and preserved after the appended path; a fragment (`#...`) is refused `invalid_url`. When a probe has no stored or draft `api_format` (and no `default_model_format`), the service's first declared format is used.

| Service/format | Probe path |
|---|---|
| `openai_chat`, `openai_embeddings`, `anthropic_messages` | `/v1/models` |
| `google_generate_content` | `/v1beta/models` |
| `systemone_jev`, `inference_router`, native/local, `jeveration`, `docling`, strata | `/health` |
| `media_discovery` (`native`) | `/health` |
| `unlimited_svg` (`/api/svg`) | `/health/ready` |

`cohere_rerank`, `/v1/ocr`, `/v1/audio/transcriptions`, `/api/tts/synthesize`,
`/v1/images/generations` and `/v1/videos` are native/local and use `/health`. Request paths and
auth headers are in `catalogue.json` `format_definitions`.

Tier mappings: conveyor `callers` -> `llm_medium`; conveyor `judge`/`ladder` -> `decision_model`;
agent `qualify` -> `llm_small`, `generator` -> `llm_medium`, `gates` -> `decision_model`;
care-bus-agents `qualify` -> `llm_small`, `research` -> `llm_medium`, `research_write` ->
`llm_large`, `gates` -> `decision_model`. Slot sync: `embedding` -> `strata_rag.embed`; `reranker`
-> `strata_rag.rerank`; `llm_medium` -> `strata_rag.chat`; `ocr` -> `strata_ingest.ocr`; `vlm` ->
`strata_ingest.vision`; `asr` -> `strata_ingest.transcribe`.

## API and roles
Conveyor keeps `service_endpoint.list`, `get`, `set`, `delete`, `test` with the DTOs above; `list`
takes no input, `get`/`delete` take `{service}`, `set` takes `{service}` + write body, `test` takes
`{service}` + test body. Conveyor roles: read `tenants:read`, write `tenants:write`.

Agent and care-bus-agents expose `GET /api/services`, `GET /api/services/{service}`,
`PUT /api/services/{service}`, `DELETE /api/services/{service}` and
`POST /api/services/{service}/test`. Roles: agent read/write `tenant_admin`; care-bus read/write
`TenantAdmin`; conveyor read `tenants:read`, write `tenants:write`. Test, PUT and DELETE use the
write role. In every app this is tenant-scoped.

## Destination policy
`destination-policy.json` is authority; HTTP is refused (HTTPS only). This applies to every
destination, including the deployment `standard_dependency` URL: no environment fallback may be
plain HTTP. Allowed: public unicast, RFC1918, Tailscale `100.64.0.0/10`, IPv6 ULA, `*.internal`
(only the suffix; bare host `internal` is refused `host_not_allowed`), `api.nonagentic.ai`.
Refused: loopback, link-local/metadata `169.254.0.0/16` and `fe80::/10`, `fd00:ec2::254`,
unspecified, multicast, non-public/reserved/documentation/benchmarking/broadcast ranges
(`not_public`; the `refuse_rules` list in the JSON is authority; NAT64 `64:ff9b::/96` is evaluated
as its embedded IPv4 address and IPv4-mapped IPv6 as IPv4), credentials in URL, malformed URLs and
fragments (`invalid_url`), and redirects (`redirect_not_allowed`). A query string on
`destination_url` is allowed and preserved when the format path is appended. A host name that does
not resolve is `unresolved_host`, and `insecure_scheme` is used only for a non-HTTPS scheme. DNS is
resolved, every address checked and the connection pinned to a checked address at connect, so a
rebinding re-resolution is refused before the socket. This guard is separate from the webhook and
source guards; do not reuse or weaken either.

## SHA-256 pin
Copy both JSON files byte-for-byte into `docs/contracts/tenant-services/v1/` in conveyor, agent and
care-bus-agents. Each repo's contract test pins the exact bytes with SHA-256 and fails on any
difference; no reformatting or newline conversion is allowed. A contract change updates the files
and pins in all three repos together.

| File | SHA-256 |
|---|---|
| `catalogue.json` | `ec6699b7f134a52332d69ad1f856756b784da0302c0b93652c61a1e1ee1373db` |
| `destination-policy.json` | `dbc6f095fb67fb3c70e08a050d7e4c97c9e8642db2d876ebc7ccc4ffcaa14f0f` |

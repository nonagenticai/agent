# channel-ingress — shared public channel webhook ingress

Phase 1 of the channel-ingress architecture (owner decisions 2026-12-31):

- **One shared public host**, `channels.nonagentic.ai`, with one path shape per binding:
  `https://channels.nonagentic.ai/api/{kind}/webhook/{binding_id}` (`kind` = `telegram` in Phase 1; any other kind
  answers 404).
- **Strict one bot per binding.** The `binding_id` is a routing key, not a secret. The provider credential
  (`X-Telegram-Bot-Api-Secret-Token`) is the authentication and stays with the owning product.
- **Standalone binary/service** in this repo (`crates/channel-ingress`, binary `channel-ingress`), not an
  `agent-api` public route. It is stateless: the route table is a mounted file, the dedupe/rate-limit maps are
  in-memory per replica.
- **Products keep their behaviour**: agent keeps its binding store, per-binding HMAC verification, sender allow-list,
  persist-before-ack and persisted dedupe; conveyor keeps its per-binding sealed secret verification and idempotency;
  carebus keeps its own webhook secret and allow-list. The ingress owns only transport hardening, routing and
  forwarding.

## Interface for deployment (gitops)

| Item | Value |
|---|---|
| Image | `ghcr.io/nonagenticai/channel-ingress` (built from `Dockerfile.channel-ingress`) |
| Binary | `/usr/local/bin/channel-ingress` |
| Port | `8110` (HTTP; `INGRESS_BIND`, default `0.0.0.0:8110`) |
| Public host | `channels.nonagentic.ai` — route only `POST /api/telegram/webhook/{binding_id}` (Cloudflare tunnel + VirtualService); keep `/healthz` and `/readyz` internal |
| Health | `GET /healthz` → `200 {"status":"ok"}`; `GET /readyz` → `200 {"status":"ready","routes":N,"kinds":["telegram"]}` (no binding ids or secrets) |
| Replicas / probe | 2+ replicas; readiness probe on `/readyz`, liveness on `/healthz` |
| Mounted file | JSON route table at the path in `INGRESS_ROUTES_FILE` (required, e.g. a ConfigMap mount) |
| Image tags | On `main`: `sha-<7-char commit>`, `main-<6-digit run number>` and `latest`; `image-channel-ingress` job in `.github/workflows/ci-public.yml` under `vars.PUBLISH_IMAGE == 'true'` |

The image is built with `GIT_SHA` (the container carries it as `CHANNEL_INGRESS_GIT_SHA`). The binary runs as UID/GID
`65532` with a read-only root filesystem compatible setup (only the mounted route file is read).

## Routing table (`INGRESS_ROUTES_FILE`)

JSON, either `{"routes": [...]}` or a bare array. Unknown fields are rejected, so a typo fails the boot/reload
instead of silently disabling a route.

```json
{
  "routes": [
    {
      "binding_id": "6f1c2a3b-4d5e-4f60-8a7b-9c0d1e2f3a4b",
      "kind": "telegram",
      "product": "agent",
      "target_url": "http://agent-edge.agent:8099",
      "enabled": true
    },
    {
      "binding_id": "01a232ee-23d6-7de2-a72f-3000e1ba877b",
      "kind": "telegram",
      "product": "conveyor",
      "target_url": "http://conveyor.conveyor:8930",
      "enabled": true
    },
    {
      "binding_id": "carebus-telegram",
      "kind": "telegram",
      "product": "carebus",
      "target_url": "http://carebus-api.care-bus:8095",
      "enabled": true
    }
  ]
}
```

| Field | Rule |
|---|---|
| `binding_id` | required, 1..=128 chars of `A-Z a-z 0-9 . _ -`; unique in the file (duplicates fail the load) |
| `kind` | required; only `telegram` is supported in Phase 1 (another value is a load error) |
| `product` | required; `agent`, `conveyor` or `carebus` |
| `target_url` | required; the owning product's internal **base** URL: `http://` or `https://`, a host, optional base path, no query or fragment. The ingress appends the product's inbound path (below). A trailing slash is trimmed. |
| `enabled` | optional, default `true`. A disabled entry behaves exactly like an unknown binding (200 no-op). |

Hot reload: the file is re-read every `INGRESS_ROUTES_RELOAD_S` (default 10; `0` disables). The bytes are compared first;
an unchanged file is a no-op. A file that fails to read or parse keeps the last good table in service and logs
`channel_ingress_routes_reload_failed`. The file is loaded at boot; a missing/invalid file stops the process by name.

### Phase 2 seam

The HTTP layer only calls the `RouteRegistry` trait (`crates/channel-ingress/src/routes.rs`):

```rust
pub trait RouteRegistry: Send + Sync {
    fn lookup<'a>(&'a self, binding_id: &'a str)
        -> Pin<Box<dyn Future<Output = Option<Route>> + Send + 'a>>;
    fn count(&self) -> usize;
}
```

Phase 1 implements it with `FileRouteRegistry` (file + hot reload). Phase 2 replaces it with a database-backed (or
cache-of-products) registry implementing the same trait — no change to the HTTP layer, proxy or tests. The Phase 2
registry also owns per-binding kind expansion (Slack, WhatsApp, email), per-tenant quotas and registration state.

## Forwarding

`POST` with the raw request body; headers forwarded are `Content-Type` and every `X-*` request header (this includes
`X-Telegram-Bot-Api-Secret-Token` and any other provider auth header), **except client-IP headers**: `CF-Connecting-IP`,
`X-Real-IP`, `X-Forwarded-For`, `True-Client-IP` and `Forwarded` are stripped before forwarding, so a caller cannot
spoof the client address a product records (e.g. agent-api's `site_channel::raw_ip`). `Host`, `Content-Length`,
`Authorization`, `User-Agent` and hop-by-hop headers are not forwarded. The client is `reqwest` (HTTP/1.1 + HTTP/2,
streaming response body relayed for 2xx), connects within 5 s, follows no redirects, ignores proxies, and bounds one
call by `INGRESS_UPSTREAM_TIMEOUT_S` (default 30).

| `product` | Inbound path appended to `target_url` | Product verifies |
|---|---|---|
| `agent` | `/api/channels/telegram/webhook/{binding_id}` (agent-edge's BYO route) | the binding's `webhook_secret` (constant-time HMAC over the secret-token header), sender allow-list, persisted `update_id` dedupe (agent-edge owns it) |
| `conveyor` | `/api/channels/{binding_id}/inbound` | the binding's `incoming_secret` named in its config, sealed in the tenant scope (`x-telegram-bot-api-secret-token`) |
| `carebus` | `/api/telegram/webhook` | carebus's own `TELEGRAM_WEBHOOK_SECRET` (constant-time) and user allow-list |

Agent edge also accepts the legacy route `POST /api/channels/telegram/webhook/{binding_id}` on
`chat.nonagentic.ai` as a migration alias (unchanged; do not remove it during Phase 1). Agent's webhook
registration/repair route now targets `https://channels.nonagentic.ai/api/telegram/webhook/{binding_id}` by default
(see env below).

### Response mapping

| Upstream (product) answer | Client (Telegram) receives | Dedupe recorded? |
|---|---|---|
| 2xx | same status, `Content-Type` and streamed body | yes (if the body has `update_id`) |
| 401 or 403 | `401 {"ok":false,"error_code":401,"description":"Unauthorized"}` | no |
| 429 | `429` with `parameters.retry_after` (from upstream `Retry-After` header or JSON `parameters.retry_after`/`retry_after`/`retry_after_s`/`error.retry_after_s`; default 1) and `Retry-After` header | no |
| 503 | `503` with `parameters.retry_after` (as above; default 5) and `Retry-After` header | no |
| any other 5xx or a 3xx | `503` with `parameters.retry_after` (default 5) and `Retry-After` header | no |
| any other 4xx | relayed unchanged (status, `Content-Type`, body) — never 200 | no |
| connect error, timeout, read error | `503` with `parameters.retry_after` (default 5) and `Retry-After` header | no |

Telegram retries any non-2xx. The ingress never turns a non-2xx upstream result into 200, and a failed delivery is
not recorded in the edge dedupe, so the retry is forwarded again.

## Request handling and hardening (in order)

1. **Kind**: only `telegram`; any other `/api/{kind}/webhook/{id}` is `404` (`{"ok":false,"error_code":404,…}`).
2. **Optional IP allow-list** (`INGRESS_TRUSTED_CIDRS`, comma/whitespace separated IPv4/IPv6 CIDRs; empty = off).
   Default is **off** because Cloudflare fronts the host: the socket peer is the tunnel/proxy, not Telegram. When
   configured, the client IP is `CF-Connecting-IP` **only when the socket peer is a trusted proxy** (loopback,
   RFC1918, link-local, IPv6 unique-local, or `100.64/10` — the in-cluster/cloudflared path, the same guard as
   agent-api's web chat), else the socket peer itself. `X-Forwarded-For` and `X-Real-IP` are ignored: from an
   untrusted peer they would spoof the allow-list or rotate the rate-limit key, and Cloudflare owns
   `CF-Connecting-IP`, not those. A missing or non-matching IP is `403`. Example Telegram ranges:
   `149.154.160.0/20`, `91.108.4.0/22`.
3. **Per-IP token bucket** (`INGRESS_RATE_PER_IP_BURST` default 120, `INGRESS_RATE_PER_IP_PER_SEC` default 60):
   exhausted → `429` with `Retry-After` and Telegram's `{"ok":false,"error_code":429,"description":"Too Many Requests:
   retry after N","parameters":{"retry_after":N}}` body. The IP key is the same client IP as above.
4. **Route lookup**: an invalid/unknown/disabled `binding_id`, or a route whose `kind` differs, is **`200 {"ok":true}`**
   — a uniform no-op, identical to duplicate handling, so the endpoint is never an existence oracle for Telegram.
5. **Per-binding token bucket** (`INGRESS_RATE_PER_BINDING_BURST` default 60, `INGRESS_RATE_PER_BINDING_PER_SEC`
   default 30): same `429` shape.
6. **Body cap**: 256 KiB (`256 * 1024` bytes). A larger `Content-Length` or stream is `413` (`error_code: 413`);
   nothing is parsed, deduped or forwarded.
7. **`update_id` dedupe**: parse the Telegram `Update` JSON; if it has an integer `update_id` already delivered for
   this binding within `INGRESS_DEDUPE_TTL_S` (default 3600) it is `200 {"ok":true}` and not forwarded. Bounded to
   `INGRESS_DEDUPE_MAX` entries (default 10000, oldest evicted). This is a first line only (per replica, in memory);
   each product keeps its persisted dedupe. A body that is not parseable JSON is forwarded unchanged (no dedupe key).
8. **Forward** to the product, map the response as above; mark the `update_id` seen only on a 2xx.

Rate-limit maps are bounded (pruned of idle buckets, hard-capped) and all state is per replica. Readiness does not
depend on the products being reachable; a product outage surfaces as `503` (with `retry_after`) on the affected
binding only.

## Environment variables

| Variable | Default | Meaning |
|---|---|---|
| `INGRESS_BIND` | `0.0.0.0:8110` | listen address |
| `INGRESS_ROUTES_FILE` | **required** | JSON route table path |
| `INGRESS_ROUTES_RELOAD_S` | `10` | re-read interval; `0` disables hot reload |
| `INGRESS_TRUSTED_CIDRS` | empty (off) | optional IP allow-list (CIDRs) |
| `INGRESS_RATE_PER_IP_BURST` | `120` | per-IP bucket capacity |
| `INGRESS_RATE_PER_IP_PER_SEC` | `60` | per-IP refill/s |
| `INGRESS_RATE_PER_BINDING_BURST` | `60` | per-binding bucket capacity |
| `INGRESS_RATE_PER_BINDING_PER_SEC` | `30` | per-binding refill/s |
| `INGRESS_DEDUPE_TTL_S` | `3600` | `update_id` dedupe lifetime |
| `INGRESS_DEDUPE_MAX` | `10000` | `update_id` dedupe entry bound |
| `INGRESS_UPSTREAM_TIMEOUT_S` | `30` | one product forwarding call |
| `LOG_FORMAT` | `json` | `json` or `pretty`; `RUST_LOG` filters (default `info`) |

Any malformed or missing required variable stops the process at boot naming the variable (values are never echoed).

Related `agent-api` variables (in the `agent` repo, for the webhook registration/repair route):

| Variable | Default | Meaning |
|---|---|---|
| `TELEGRAM_WEBHOOK_PUBLIC_BASE` | unset | base for `https://…/api/telegram/webhook/{binding_id}`; unset falls back to `WEBCHAT_PUBLIC_BASE`, else `https://channels.nonagentic.ai` |
| `WEBCHAT_PUBLIC_BASE` | unset | web chat widget/API base (`https://chat.nonagentic.ai` when unset); also the legacy single-base override for the Telegram webhook base |

The repair route (`POST /api/jobs/{job}/channel-bindings/{id}/webhook-repair`) compares Telegram's registered URL
against `<base>/api/telegram/webhook/{binding_id}` and calls `setWebhook` (pending updates kept) when it differs.
`agent-edge`'s webhook health (`url_matches`) accepts both the ingress path and the legacy
`/api/channels/telegram/webhook/{binding_id}` path.

## What Phase 2 replaces

- `RouteRegistry` implementation: a DB-backed registry (bindings owned by the products, exposed through an internal
  interface or synced from them) replaces `FileRouteRegistry` and the mounted file.
- Strict mTLS / `AuthorizationPolicy` between the ingress and the products' internal inbound endpoints; in Phase 1
  the products' internal routes are reachable in-cluster and their public host exposure is blocked separately.
- Webhook registration/repair moved out of product repair routes (or kept, now against the ingress URL); the ingress
  gains registration state and `getWebhookInfo` health.
- Per-tenant quotas, per-provider kinds (`kind` = Slack, WhatsApp, email) with their own verification adapters,
  customer custom hostnames. The URL shape and route-table schema are designed to carry this without changing the
  forwarding contract.

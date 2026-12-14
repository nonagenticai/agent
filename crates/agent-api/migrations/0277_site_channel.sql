-- 0277 — the public site channel's protocol state: TAP (Web Bot Auth / Visa TAP) replay cache and
-- UCP (zero-price checkout) checkouts, orders and Idempotency-Key storage.
--
-- These endpoints are anonymous public protocol doors (the port of nonagentic.ai's chat-bridge
-- TAP/UCP surface), not tenant-scoped: there is no tenant context on the request, so these are
-- app-wide protocol tables (Class::Protocol: no tenant_id, no RLS, agent_app only), never readable
-- by agent_platform because a checkout/order carries a buyer's email. They are bounded by expiry
-- and the retention sweep (site_channel::purge_expired): nonces and idempotency keys are deleted
-- once expired, checkouts 7 days after expiry, orders after 365 days.
-- Forward-only (pre-prod), re-runnable (IF NOT EXISTS).

-- Replay cache for Visa TAP nonces (agent-browser-auth / agent-payer-auth make the nonce
-- mandatory and a repeat must be refused for the signature's 8-minute life). Keyed per signer,
-- since a nonce is only unique per signer. Insert-if-absent is the atomic check.
--
-- There is deliberately NO directory-cache table: key directories are cached in the process (the
-- URL is attacker-chosen, so a table would let anyone add rows by naming new directories).
CREATE TABLE IF NOT EXISTS tap_nonces (
    agent       text NOT NULL CHECK (btrim(agent) <> '' AND char_length(agent) <= 2048),
    nonce       text NOT NULL CHECK (btrim(nonce) <> '' AND char_length(nonce) <= 512),
    expires_at  timestamptz NOT NULL,
    PRIMARY KEY (agent, nonce)
);
CREATE INDEX IF NOT EXISTS tap_nonces_expires_idx ON tap_nonces (expires_at);

-- One row per checkout session. `line_items` is the platform's request as accepted
-- ([{id, item_id, quantity}]); prices and titles are derived from the catalogue at read time.
-- `buyer` keeps the standard buyer fields only (bounded strings). `messages` holds the business
-- outcome of the last Complete until the next Update replaces it. `order_permalink` is the order's
-- permalink_url (kept so a GET by the same platform returns the same order).
CREATE TABLE IF NOT EXISTS ucp_checkouts (
    id               text PRIMARY KEY
        CHECK (id ~ '^chk_[A-Za-z0-9_-]{10,64}$'),
    ip_hash          text NOT NULL CHECK (btrim(ip_hash) <> ''),
    agent_profile    text NOT NULL CHECK (btrim(agent_profile) <> ''),
    client_label     text NOT NULL CHECK (char_length(client_label) <= 200),
    line_items       jsonb NOT NULL CHECK (jsonb_typeof(line_items) = 'array'),
    buyer            jsonb CHECK (buyer IS NULL OR jsonb_typeof(buyer) = 'object'),
    buyer_email      text CHECK (buyer_email IS NULL OR char_length(buyer_email) <= 254),
    status           text NOT NULL CHECK (status IN (
                         'incomplete', 'requires_escalation', 'ready_for_complete',
                         'complete_in_progress', 'completed', 'canceled')),
    messages         jsonb CHECK (messages IS NULL OR jsonb_typeof(messages) = 'array'),
    order_id         text,
    order_label      text,
    order_permalink  text,
    created_at       timestamptz NOT NULL DEFAULT now(),
    updated_at       timestamptz NOT NULL DEFAULT now(),
    expires_at       timestamptz NOT NULL
);
CREATE INDEX IF NOT EXISTS ucp_checkouts_expires_idx ON ucp_checkouts (expires_at);
CREATE INDEX IF NOT EXISTS ucp_checkouts_profile_idx ON ucp_checkouts (agent_profile);

-- The order row a completed zero-price checkout writes: exactly one per checkout, enforced by the
-- UNIQUE checkout_id inside the same transaction that claims the completion. Amount is always 0.
-- The checkout is transient (purged 7 days after its expiry) while the order is the fulfilment
-- record: ON DELETE SET NULL keeps the order after its checkout is swept, and the order itself is
-- retained 365 days (site_channel::purge_expired). checkout_id is therefore nullable.
CREATE TABLE IF NOT EXISTS ucp_orders (
    order_id     text PRIMARY KEY CHECK (order_id ~ '^ord_[A-Za-z0-9_-]{10,64}$'),
    checkout_id  text UNIQUE REFERENCES ucp_checkouts (id) ON DELETE SET NULL,
    email        text NOT NULL CHECK (char_length(email) <= 254),
    language     text NOT NULL CHECK (language IN ('en', 'nl', 'pl', 'fr', 'es', 'de', 'ar', 'he')),
    label        text NOT NULL CHECK (char_length(label) <= 200),
    amount       integer NOT NULL DEFAULT 0 CHECK (amount = 0),
    currency     text NOT NULL DEFAULT 'EUR' CHECK (currency = 'EUR'),
    status       text NOT NULL DEFAULT 'placed' CHECK (status IN ('placed', 'fulfilled', 'failed', 'canceled')),
    created_at   timestamptz NOT NULL DEFAULT now()
);
CREATE INDEX IF NOT EXISTS ucp_orders_created_idx ON ucp_orders (created_at);

-- Idempotency-Key store (checkout REST: keep the result at least 24h, replay it for the same body,
-- 409 for a different one). Scoped per network and platform profile. A row with NULL `status` is
-- in flight; a second request with that key meanwhile is refused 409 rather than run twice.
CREATE TABLE IF NOT EXISTS ucp_idempotency (
    scope         text NOT NULL,
    key           text NOT NULL,
    fingerprint   text NOT NULL,
    status        integer,
    response      text,
    created_at    timestamptz NOT NULL DEFAULT now(),
    expires_at    timestamptz NOT NULL,
    PRIMARY KEY (scope, key)
);
CREATE INDEX IF NOT EXISTS ucp_idempotency_expires_idx ON ucp_idempotency (expires_at);

REVOKE ALL ON tap_nonces, ucp_checkouts, ucp_orders, ucp_idempotency FROM PUBLIC;
REVOKE ALL ON tap_nonces, ucp_checkouts, ucp_orders, ucp_idempotency FROM agent_runtime;
REVOKE ALL ON tap_nonces, ucp_checkouts, ucp_orders, ucp_idempotency FROM agent_platform;
GRANT SELECT, INSERT, UPDATE, DELETE ON tap_nonces, ucp_checkouts, ucp_orders, ucp_idempotency TO agent_app;

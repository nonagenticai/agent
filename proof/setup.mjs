/**
 * Proof-only fixture: add one tenant knowledge passage whose FIRST sentence is the
 * linkifier's test sentence, so the deterministic fake LLM can echo it in a
 * shipping answer. The customer never types a lookup key (owner KYC ruling); this
 * is the tenant admin's own document, uploaded through the product API.
 *
 * Runs after the platform-stack smoke (journey.json exists) and before the BDD
 * suite. Env, all set by the stack: PS_E2E_WEB, PS_E2E_IDP, PS_E2E_JOURNEY.
 */

import { readFileSync } from 'node:fs';

const env = (name) => {
  const value = process.env[name];
  if (!value) throw new Error(`missing required env: ${name}`);
  return value.replace(/\/$/, '');
};

const WEB = env('PS_E2E_WEB');
const IDP = env('PS_E2E_IDP');
const journey = JSON.parse(readFileSync(env('PS_E2E_JOURNEY'), 'utf8'));

const SENTENCE =
  'Support is at acme.com or ops@acme.com for anything the shipping policy does not cover.';

const sleep = (ms) => new Promise((resolve) => setTimeout(resolve, ms));

async function adminToken() {
  const q = new URLSearchParams({
    persona: 'ta',
    sub: journey.admin.sub,
    email: journey.admin.email,
  });
  const response = await fetch(`${IDP}/__mint?${q}`);
  if (!response.ok) throw new Error(`mint ta -> ${response.status}`);
  const body = await response.json();
  if (!body.access_token) throw new Error('mint ta returned no access_token');
  return body.access_token;
}

async function api(path, init = {}) {
  const token = await adminToken();
  const response = await fetch(`${WEB}${path}`, {
    ...init,
    headers: { authorization: `Bearer ${token}`, ...(init.headers ?? {}) },
  });
  return response;
}

async function shippingStoreId() {
  // The kind row names the store by key/path; the upload route needs its UUID.
  let wanted = '';
  const kinds = await api(`/api/jobs/${journey.job}/knowledge-kinds`);
  if (kinds.ok) {
    const body = await kinds.json();
    const row = (body.rows ?? body ?? []).find((r) => r.kind === 'shipping');
    wanted = String(row?.store ?? '');
  }
  const stores = await api('/api/knowledge/stores');
  if (!stores.ok) throw new Error(`GET /api/knowledge/stores -> ${stores.status}`);
  const body = await stores.json();
  const list = Array.isArray(body) ? body : (body.items ?? []);
  const hit =
    (wanted && list.find((s) => String(s.id) === wanted)) ||
    (wanted && list.find((s) => String(s.key) === wanted || String(s.path) === wanted)) ||
    list.find((s) => /shipping/.test(String(s.key ?? '')) || /shipping/.test(String(s.path ?? '')));
  if (!hit?.id) throw new Error(`no shipping knowledge store on this journey (kind store ${wanted || 'unset'})`);
  return hit.id;
}

const until = Date.now() + 90_000;
let uploaded = false;
while (Date.now() < until) {
  const store = await shippingStoreId();
  const form = new FormData();
  form.append('language', 'en');
  form.append(
    'file',
    new Blob([`# Proof support address\n\n${SENTENCE}\n`], { type: 'text/markdown' }),
    'proof-support-address.md',
  );
  const response = await api(`/api/knowledge/stores/${encodeURIComponent(String(store))}/upload`, {
    method: 'POST',
    body: form,
  });
  const text = await response.text();
  if (response.ok) {
    uploaded = true;
    console.log(`[setup] seeded the proof passage in ${store}`);
    break;
  }
  if (response.status === 409 && /provision_pending|store_not_bound/.test(text)) {
    await sleep(2_000);
    continue;
  }
  throw new Error(`upload -> ${response.status}: ${text.slice(0, 400)}`);
}
if (!uploaded) throw new Error('the shipping store was still provisioning after 90 s');

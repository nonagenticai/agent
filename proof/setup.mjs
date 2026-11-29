/**
 * Proof-only fixture: add one tenant knowledge passage whose FIRST sentence is the
 * linkifier's test sentence, so the deterministic fake LLM can echo it in a
 * shipping answer. The customer never types a lookup key (owner KYC ruling); this
 * is the tenant admin's own document, uploaded through the product API.
 *
 * Runs after the platform-stack smoke (journey.json exists) and before the BDD
 * suite. Env, all set by the stack: PS_E2E_WEB, PS_E2E_IDP, PS_E2E_JOURNEY.
 */

import { execFileSync } from 'node:child_process';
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

/**
 * The console proof needs a case whose gate step carries verdicts. This local
 * stack runs with the Laya gates skipped, so no runtime case has one; seed the
 * exact `case_event` shape the runtime writes (the row is append-only and this
 * database is disposable). The seeded case is the newest one.
 */
function seedGateEvent() {
  const owner = process.env.PS_E2E_OWNER_URL;
  if (!owner) {
    console.log('[setup] PS_E2E_OWNER_URL unset: the console proof has no gate fixture');
    return;
  }
  const body = JSON.stringify({
    point: 'R1',
    verdict: 'pass',
    latency_ms: 42,
    verdicts: [
      { key: 'grounded', label: 'Grounded', value: 'yes', confidence: 0.9 },
      { key: 'no_id', label: 'No id', value: 'yes', confidence: 0.95 },
    ],
  });
  const sql =
    "insert into case_event (tenant_id, job_id, case_id, kind, body) " +
    "select tenant_id, job_id, case_id, 'gate', $body$" +
    body +
    "$body$::jsonb from agent_case order by updated_at desc limit 1";
  execFileSync('psql', [owner, '-v', 'ON_ERROR_STOP=1', '-tAc', sql], { encoding: 'utf8' });
  console.log('[setup] seeded the gate fixture on the newest case');
}

seedGateEvent();

/**
 * The proof opens one chat per scenario, all from 127.0.0.1. The binding's
 * durable limits (agent-api) default to 10 new sessions per IP per hour; raise
 * them through the product API so a re-run is not refused. The edge's in-process
 * bucket resets with the process (run-local.sh restarts the stack on --fresh).
 */
async function raiseBindingLimits() {
  const token = await adminToken();
  const headers = { authorization: `Bearer ${token}` };
  const list = await fetch(`${WEB}/api/jobs/${journey.job}/channel-bindings`, { headers });
  if (!list.ok) throw new Error(`GET channel-bindings -> ${list.status}`);
  const body = await list.json();
  const items = Array.isArray(body) ? body : (body.items ?? []);
  const binding =
    items.find((b) => b.id === journey.binding) ?? items.find((b) => b.kind === 'web_chat');
  if (!binding) throw new Error('no web chat binding on this journey');
  const settings = {
    ...(binding.settings ?? {}),
    limits: {
      ...(binding.settings?.limits ?? {}),
      sessions_per_ip_hour: 1000,
      msgs_per_ip_10m: 1000,
      msgs_per_session_hour: 1000,
      msgs_per_minute: 1000,
    },
  };
  const response = await fetch(`${WEB}/api/jobs/${journey.job}/channel-bindings/${binding.id}`, {
    method: 'PUT',
    headers: { ...headers, 'content-type': 'application/json' },
    body: JSON.stringify({ settings }),
  });
  if (!response.ok) {
    throw new Error(`raise binding limits -> ${response.status}: ${(await response.text()).slice(0, 300)}`);
  }
  console.log('[setup] binding session limits raised for the proof');
}

await raiseBindingLimits();

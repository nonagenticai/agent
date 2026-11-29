#!/usr/bin/env node
/**
 * Create the proof's demo tenant THROUGH THE PRODUCT'S OWN ROUTES.
 *
 * Nothing is written to a database and no fixture is applied: every step below is
 * an HTTP call a person's clicks would make. The result is a tenant, a job, its
 * knowledge documents, a published customer web-chat binding and the staff side —
 * all rows the product created. What the runner needs afterwards is written to
 * `target/proof/journey.json` (ids only, never a secret).
 *
 *   node proof/provision-tenant.mjs
 *
 * Identity sources (one interface, chosen by IDP):
 *   IDP=fake      the platform stack's fake IdP mints any persona (`IDP_URL/__mint`)
 *   IDP=keycloak  the real realm; tokens are captured outside and passed in
 *                 (`PROOF_SA_TOKEN`, optional `PROOF_TA_TOKEN`)
 *
 * Idempotent by tenant name and job key: a second run reuses what the first made.
 */
import { mkdir, writeFile } from 'node:fs/promises';
import path from 'node:path';
import { fileURLToPath } from 'node:url';

const here = path.dirname(fileURLToPath(import.meta.url));
const env = (name, fallback = '') => (process.env[name] ?? '').trim() || fallback;
const required = (...names) => {
  const missing = names.filter((n) => !env(n));
  if (missing.length) throw new Error(`missing required env: ${missing.join(', ')}`);
  return Object.fromEntries(names.map((n) => [n, env(n)]));
};

const IDP = env('IDP', 'keycloak');
const API = env('AGENT_API', 'https://agent.nonagentic.ai');
const EDGE = env('AGENT_EDGE', 'https://chat.nonagentic.ai');
const OUT = env('PROOF_JOURNEY', path.join(here, '..', 'target', 'proof', 'journey.json'));
// The demo subject. Its first sentence is what the answer stage cites, so it must
// carry both the bare host (linked) and the address (never linked) in one sentence.
const DEMO_HOST = env('PROOF_HOST', 'proof-demo.example.com');
const DEMO_EMAIL = env('PROOF_EMAIL', `support@${env('PROOF_HOST', 'proof-demo.example.com')}`);
const QUESTION = env('PROOF_QUESTION', 'How long does shipping take and how is it packed?');
const TENANT_NAME = env('PROOF_TENANT_NAME', 'Agent Proof Demo');
const JOB_KEY = env('PROOF_JOB_KEY', 'proof_demo');
const JOB_TEMPLATE = env('PROOF_JOB_TEMPLATE', '');
const ADMIN_EMAIL = env('PROOF_ADMIN_EMAIL', '');
const STAFF_EMAIL = env('PROOF_STAFF_EMAIL', '');
const STORE_KEY = 'proof-demo-knowledge';

const sleep = (ms) => new Promise((r) => setTimeout(r, ms));

// ---- identity -----------------------------------------------------------------
let TA_TOKEN = env('PROOF_TA_TOKEN');
let SA_TOKEN = env('PROOF_SA_TOKEN');
let fakeMint = null;
async function mint(who, persona) {
  if (who === 'sa' && SA_TOKEN) return SA_TOKEN;
  if (who === 'ta' && TA_TOKEN) return TA_TOKEN;
  if (!fakeMint) throw new Error(`no credential for ${who}: set PROOF_${who.toUpperCase()}_TOKEN`);
  return fakeMint(persona);
}

// ---- http ---------------------------------------------------------------------
async function api(who, persona, method, url, body, { tolerant = false, accept = [200, 201, 202] } = {}) {
  const token = await mint(who, persona);
  const headers = { authorization: `Bearer ${token}` };
  if (body !== undefined) headers['content-type'] = 'application/json';
  const response = await fetch(`${API}${url}`, {
    method,
    headers,
    body: body === undefined ? undefined : JSON.stringify(body),
    signal: AbortSignal.timeout(120_000),
  });
  const text = await response.text();
  let json = null;
  try {
    json = text ? JSON.parse(text) : null;
  } catch {
    json = null;
  }
  if (!accept.includes(response.status) && !tolerant) {
    throw new Error(`${method} ${url} -> ${response.status} ${text.slice(0, 400)}`);
  }
  return { status: response.status, json, text, ok: accept.includes(response.status) };
}
const itemsOf = (json) => (Array.isArray(json) ? json : (json?.items ?? json?.rows ?? []));

async function main() {
  if (IDP === 'fake') {
    const { IDP_URL } = required('IDP_URL');
    fakeMint = async (persona) => {
      const q = new URLSearchParams({ persona });
      if (persona === 'ta' && ADMIN_EMAIL) q.set('email', ADMIN_EMAIL);
      if (persona === 'ag' && STAFF_EMAIL) q.set('email', STAFF_EMAIL);
      const response = await fetch(`${IDP_URL}/__mint?${q}`);
      if (!response.ok) throw new Error(`fake IdP mint ${persona} -> ${response.status}`);
      return (await response.json()).access_token;
    };
  } else {
    required('PROOF_SA_TOKEN');
  }

  const journey = {
    schema: 'agent-proof-journey/1',
    target: IDP === 'fake' ? 'local' : 'live',
    agent_url: API,
    api_url: API,
    edge_url: EDGE,
    demo_host: DEMO_HOST,
    demo_email: DEMO_EMAIL,
    question: QUESTION,
    idp: IDP === 'fake' ? { kind: 'fake', url: env('IDP_URL') } : { kind: 'keycloak', issuer: env('KEYCLOAK_ISSUER', 'https://auth.nonagentic.ai/realms/agent') },
  };

  // 1. the tenant, through the product's own early-access invite (the same approve
  //    as the signup queue; a reused Keycloak identity is seated, not recreated).
  const adminEmail = ADMIN_EMAIL || `proof-admin-${Date.now()}@${DEMO_HOST}`;
  const invited = await api('sa', 'sa', 'POST', '/api/signup-approvals/invite', {
    email: adminEmail,
    name: 'Proof Admin',
    company: TENANT_NAME,
    tenantName: TENANT_NAME,
    locale: 'en',
    residency: 'eu',
  }, { tolerant: true });
  journey.admin = { email: adminEmail, sub: '' };
  if (invited.ok) {
    journey.tenant = invited.json?.tenant?.id ?? '';
    if (!journey.tenant) {
      throw new Error(`invite answered ${invited.status} without a tenant: ${invited.text.slice(0, 300)}`);
    }
  } else if (invited.status === 409) {
    // The address already belongs to a workspace: its admin already holds a tenant.
    // ONLY 409 falls through here — a 400/403/422 is a real refusal and must be seen.
    const me = await api('ta', 'ta', 'GET', '/api/me', undefined, { tolerant: true });
    journey.tenant = me.json?.tenant?.id ?? '';
    if (me.status !== 200 || !journey.tenant) {
      throw new Error(`invite 409 and GET /api/me gave no tenant (${me.status} ${me.text.slice(0, 200)})`);
    }
    console.log(`[provision] reusing existing tenant ${journey.tenant} for ${adminEmail}`);
  } else {
    throw new Error(`invite -> ${invited.status}: ${invited.text.slice(0, 400)}`);
  }
  if (IDP === 'fake') TA_TOKEN = await fakeMint('ta');

  // 2. the tenant becomes usable (provisioning + licence gate run on first sign-in)
  for (let end = Date.now() + 180_000; ; ) {
    const me = await api('ta', 'ta', 'GET', '/api/me', undefined, { tolerant: true });
    if (me.status === 200) {
      journey.tenant = me.json?.tenant?.id ?? me.json?.tenant_id ?? journey.tenant;
      journey.admin.sub = me.json?.sub ?? me.json?.user?.sub ?? '';
      break;
    }
    if (Date.now() > end) throw new Error(`the tenant admin cannot use the tenant after 180 s (GET /api/me -> ${me.status} ${me.text.slice(0, 200)})`);
    await sleep(3_000);
  }

  // 3. the job, from a published platform template when one is offered
  let jobs = itemsOf((await api('ta', 'ta', 'GET', '/api/jobs', undefined, { tolerant: true })).json);
  let job = jobs.find((j) => j.key === JOB_KEY);
  if (!job) {
    const catalogue = itemsOf((await api('ta', 'ta', 'GET', '/api/job-templates', undefined, { tolerant: true })).json?.templates);
    const template = (JOB_TEMPLATE && catalogue.find((t) => String(t.key ?? t.template).includes(JOB_TEMPLATE)))
      || catalogue.find((t) => t.recommended)
      || catalogue.find((t) => /customer_care/.test(String(t.key ?? t.template)))
      || catalogue[0];
    if (!template) throw new Error('no published job template is offered to this tenant; set PROOF_JOB_TEMPLATE');
    const created = await api('ta', 'ta', 'POST', '/api/jobs', { template: template.template, key: JOB_KEY, label: 'Proof demo job' });
    job = created.json;
    console.log(`[provision] job ${job.key} created from template ${template.key ?? template.template}`);
  } else {
    console.log(`[provision] reusing job ${job.key}`);
  }
  journey.job = job.key ?? JOB_KEY;

  // 4. the demo document, uploaded as the tenant's own knowledge
  const kinds = (await api('ta', 'ta', 'GET', `/api/jobs/${journey.job}/knowledge-kinds`, undefined, { tolerant: true })).json?.rows ?? [];
  if (!kinds.length) throw new Error('the job offers no knowledge kind to bind a document to');
  const stores = itemsOf((await api('ta', 'ta', 'GET', '/api/knowledge/stores', undefined, { tolerant: true })).json);
  let store = stores.find((s) => s.key === STORE_KEY);
  if (!store) {
    store = (await api('ta', 'ta', 'POST', '/api/knowledge/stores', { key: STORE_KEY, label: 'Proof demo knowledge', kind: 'leaf' })).json;
    console.log(`[provision] knowledge store ${STORE_KEY} created`);
  }
  const kind = kinds.find((k) => /shipping|faq|knowledge/i.test(`${k.stage} ${k.kind}`)) ?? kinds[0];
  await api('ta', 'ta', 'PUT', `/api/jobs/${journey.job}/knowledge-kinds/${encodeURIComponent(kind.stage)}/${encodeURIComponent(kind.kind)}`, {
    store: store.path ?? store.key,
  });
  const body = `# Shipping\n\nOur shop ships every order in three working days and tracks it at ${DEMO_HOST}; write to ${DEMO_EMAIL} if a parcel goes missing.\n`;
  await uploadWithRetry(store.id, `${STORE_KEY}.md`, body);
  console.log(`[provision] document bound to ${kind.stage}/${kind.kind} in ${STORE_KEY}`);

  // 5. the customer web-chat binding, published so no sign-in is needed
  const bindings = itemsOf((await api('ta', 'ta', 'GET', `/api/jobs/${journey.job}/channel-bindings`, undefined, { tolerant: true })).json);
  let binding = bindings.find((b) => b.kind === 'web_chat' && b.side === 'customer');
  if (!binding) {
    binding = (await api('ta', 'ta', 'POST', `/api/jobs/${journey.job}/channel-bindings`, {
      kind: 'web_chat',
      side: 'customer',
      label: 'Proof website chat',
      settings: { display: { title: 'Proof demo', greeting: 'Hi! How can we help?', colour: '#1f6f5c' }, turnstile: { mode: 'off' } },
    })).json;
  }
  journey.binding = binding.id;
  journey.widget_key = binding.external_id;
  if (!journey.widget_key) throw new Error(`the binding carries no widget key: ${JSON.stringify(binding).slice(0, 200)}`);
  // The journey is what the proof runs on, so it is written before the release: a draft the
  // platform refuses to release still has a real tenant, job, knowledge and customer binding,
  // and the blocker is recorded below instead of discarding the ids that were created.
  await mkdir(path.dirname(OUT), { recursive: true });
  await writeFile(OUT, `${JSON.stringify(journey, null, 2)}\n`, { mode: 0o600 });

  // 6. the release that makes the binding answer with this design, then publish.
  //    `ReleaseReadiness` = {job, release_id, routing_ready, blocking[], warnings[]}:
  //    there is no `ready` flag — the draft is releasable when `blocking` is empty.
  const readiness = await api('ta', 'ta', 'GET', `/api/jobs/${journey.job}/release-readiness?of=draft`, undefined, { tolerant: true });
  if (readiness.status !== 200) {
    throw new Error(`release-readiness -> ${readiness.status} ${readiness.text.slice(0, 300)}`);
  }
  const blocking = readiness.json?.blocking ?? [];
  if (blocking.length) {
    journey.release = {
      applied: false,
      reason: 'release_not_ready',
      blocking: blocking.map((b) => `${b.code} ${b.subject}: ${b.message}`),
    };
    const why = blocking.slice(0, 6).map((b) => `${b.code} ${b.subject}: ${b.message}`).join('; ');
    console.warn(`[provision] draft NOT released (${blocking.length} blocking): ${why}`);
    console.warn('[provision] the binding stays in its test env; the webchat proof runs against the draft');
  } else {
    const cut = await api('ta', 'ta', 'POST', `/api/jobs/${journey.job}/releases`, { apply: true }, { tolerant: true });
    if (!cut.ok) throw new Error(`cut+apply -> ${cut.status} ${cut.text.slice(0, 400)}`);
    if (binding.env !== 'prod') {
      const published = await api('ta', 'ta', 'POST', `/api/jobs/${journey.job}/channel-bindings/${binding.id}/publish`, {}, { tolerant: true });
      if (!published.ok) throw new Error(`publish the customer binding -> ${published.status} ${published.text.slice(0, 300)}`);
    }
    journey.release = { applied: true };
  }

  await writeFile(OUT, `${JSON.stringify(journey, null, 2)}\n`, { mode: 0o600 });
  console.log(`[provision] journey written to ${OUT}`);
  console.log(`[provision] tenant ${journey.tenant} job ${journey.job} widget ${journey.widget_key}`);
}

/** The store is created in strata by an outbox worker: 409 store_not_bound means "not yet". */
async function uploadWithRetry(storeId, filename, text) {
  const token = await mint('ta', 'ta');
  for (let end = Date.now() + 180_000; ; ) {
    const form = new FormData();
    form.append('language', 'en');
    form.append('file', new Blob([text], { type: 'text/markdown' }), filename);
    const response = await fetch(`${API}/api/knowledge/stores/${storeId}/upload`, {
      method: 'POST',
      headers: { authorization: `Bearer ${token}` },
      body: form,
      signal: AbortSignal.timeout(120_000),
    });
    const body = await response.text();
    if (response.ok) return;
    if (!/provision_pending|store_not_bound/.test(body) || Date.now() > end) {
      throw new Error(`upload ${filename} -> ${response.status} ${body.slice(0, 300)}`);
    }
    await api('ta', 'ta', 'POST', '/api/knowledge/stores/ensure', {}, { tolerant: true });
    await sleep(3_000);
  }
}

main().catch((error) => {
  console.error(`provision failed: ${error.message}`);
  process.exit(1);
});

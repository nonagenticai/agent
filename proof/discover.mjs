#!/usr/bin/env node
/**
 * Discover the demo tenant the proof runs on — nothing is seeded.
 *
 * The proof targets a tenant that already exists in production (the owner's
 * "Demo Retail"). This script reads that tenant THROUGH THE PRODUCT'S OWN ROUTES
 * and records what it found in `target/proof/journey.json`:
 *
 *   GET  /api/me                                  who we are, acting in the tenant
 *   GET  /api/jobs                                the job
 *   GET  /api/jobs/{job}/channel-bindings         the customer web-chat binding
 *   GET  /api/jobs/{job}/knowledge-kinds          kinds + the template's pack refs
 *   GET  /api/jobs/{job}/knowledge/coverage       which kinds have any knowledge
 *   POST /api/knowledge/query                     the tenant's own passages
 *
 * From the retrieved passages it derives the proof's question, the phrase the
 * answer must repeat, and the host/address the widget must (not) linkify. None of
 * that is written into the repository: it is read from the tenant's corpus on the
 * run, so a different corpus asks different questions.
 *
 * With PROOF_PROVISION=1 it also performs the two idempotent product-route writes
 * a demo needs, and nothing else:
 *   - pin the platform packs named by PROOF_PACKS (no pack is named in code or docs
 *     defaults; the operator supplies the pins the tenant may search), and
 *   - create a TEST customer web-chat binding when the job has none.
 * No tenant is created, no document is uploaded, no row is inserted directly.
 *
 *   PROOF_TENANT=<uuid> PROOF_SA_TOKEN=<bearer> node proof/discover.mjs
 *   PROOF_TENANT=<uuid> PROOF_SA_TOKEN=<bearer> PROOF_PROVISION=1 \
 *     PROOF_PACKS='support/policy.returns=retail/eu-consumer-law@3' node proof/discover.mjs
 *
 * Exit 0 when a journey with an answerable corpus was written; 1 otherwise.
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

const API = env('AGENT_API', 'https://agent.nonagentic.ai').replace(/\/$/, '');
const EDGE = env('AGENT_EDGE', 'https://chat.nonagentic.ai').replace(/\/$/, '');
const TENANT = env('PROOF_TENANT');
const TOKEN = env('PROOF_SA_TOKEN') || env('PROOF_TOKEN');
const JOB = env('PROOF_JOB');
const PROVISION = env('PROOF_PROVISION') === '1';
const PACKS = env('PROOF_PACKS');
const OUT = env('PROOF_JOURNEY', path.join(here, '..', 'target', 'proof', 'journey.json'));
const PASSAGES = Math.max(1, Number(env('PROOF_PASSAGES', '8')));

// The kind's own name is the query: the job's vocabulary, never a fact from this repo.
const probeFor = (kind) => kind.split('.').filter(Boolean).pop() ?? kind;

const itemsOf = (json) => (Array.isArray(json) ? json : (json?.items ?? json?.rows ?? []));

async function api(method, url, body, { accept = [200, 201, 202, 204] } = {}) {
  const headers = { authorization: `Bearer ${TOKEN}`, 'x-active-tenant-id': TENANT };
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
  if (!accept.includes(response.status)) {
    throw new Error(`${method} ${url} -> ${response.status}: ${text.slice(0, 500)}`);
  }
  return { status: response.status, json, text };
}

// ---- corpus -------------------------------------------------------------------

const normalize = (text) =>
  String(text ?? '')
    .replace(/\s+/g, ' ')
    .replace(/[“”]/g, '"')
    .trim();

const words = (text) =>
  normalize(text)
    .toLowerCase()
    .replace(/[^a-z0-9à-ÿ' ]+/g, ' ')
    .split(/\s+/)
    .filter(Boolean);

const SENTENCE_END = /(?<=[.?!])\s+/;

/** The corpus's own questions, in order, longest first: a customer asked them already. */
function questionsIn(passage) {
  return normalize(passage)
    .split(SENTENCE_END)
    .map((s) => s.trim())
    .filter((s) => s.endsWith('?') && s.length >= 12 && s.length <= 300)
    .sort((x, y) => y.length - x.length);
}

const HOST = /\b((?:[a-z0-9](?:[a-z0-9-]*[a-z0-9])?\.)+(?:com|net|org|io|nl|be|de|eu|co|uk|dev|app|ai))\b/gi;
const EMAIL = /\b[A-Za-z0-9._%+-]+@[A-Za-z0-9.-]+\.[A-Za-z]{2,}\b/g;

/** Bare hosts and addresses the widget may have to render. `https://x` is not bare. */
function linkMaterial(passage) {
  const text = String(passage ?? '');
  const hosts = new Set();
  const emails = new Set();
  for (const match of text.matchAll(EMAIL)) emails.add(match[0]);
  const withoutEmails = text.replace(EMAIL, ' ');
  const withoutUrls = withoutEmails.replace(/\bhttps?:\/\/\S+/gi, ' ');
  for (const match of withoutUrls.matchAll(HOST)) {
    const host = match[1].toLowerCase();
    const at = match.index ?? 0;
    const before = withoutUrls.slice(Math.max(0, at - 1), at);
    if (before === '@' || before === '.' || before === '/') continue; // part of an address or a URL
    hosts.add(host);
  }
  return { hosts: [...hosts], emails: [...emails] };
}

// ---- steps --------------------------------------------------------------------

async function chooseBinding(job) {
  const list = itemsOf((await api('GET', `/api/jobs/${job}/channel-bindings`)).json);
  const chat = list.filter(
    (b) => b.kind === 'web_chat' && b.side === 'customer' && b.enabled !== false,
  );
  const pick = chat.find((b) => b.env === 'test') ?? chat.find((b) => b.env === 'prod');
  if (pick) return pick;
  if (!PROVISION) {
    throw new Error(
      `job ${job} has no enabled customer web-chat binding; re-run with PROOF_PROVISION=1 to create its TEST binding`,
    );
  }
  const created = await api('POST', `/api/jobs/${job}/channel-bindings`, {
    kind: 'web_chat',
    side: 'customer',
    label: 'Proof website chat',
    // The proof opens the demo page as a known customer (the console's "Try it"):
    // that needs the binding's own HS256 identity, and automation cannot answer Turnstile.
    settings: { identity: { mode: 'hs256' }, turnstile: { mode: 'off' } },
  });
  const binding = created.json;
  console.log(`[discover] created ${binding.env} web-chat binding ${binding.external_id}`);
  return binding;
}

/**
 * A TEST binding's demo page needs a 120 s assertion minted by the product
 * (`…/test-session`); a PROD binding's page needs nothing. The same call is made
 * by the webchat step at run time — here it proves the binding is usable, and
 * makes the identity secret the first time when provisioning is allowed.
 */
async function testSessionUrl(job, binding) {
  if (binding.env !== 'test') return null;
  const mint = () =>
    api('POST', `/api/jobs/${job}/channel-bindings/${binding.id}/test-session`, {
      customer_ref: 'proof-demo',
    });
  let minted;
  try {
    minted = await mint();
  } catch (error) {
    if (!/identity_not_configured/.test(String(error.message)) || !PROVISION) throw error;
    await api('POST', `/api/jobs/${job}/channel-bindings/${binding.id}/identity-secret`, {});
    console.log('[discover] made the binding identity secret');
    minted = await mint();
  }
  return minted.json?.url ?? null;
}

/** `stage/kind=key@version` pairs (comma or semicolon separated), or a JSON object. */
function wantedPacks() {
  if (!PACKS) return new Map();
  const map = new Map();
  if (PACKS.startsWith('{')) {
    for (const [k, v] of Object.entries(JSON.parse(PACKS))) {
      map.set(k, Array.isArray(v) ? v : [v]);
    }
    return map;
  }
  for (const pair of PACKS.split(/[;,]/).map((s) => s.trim()).filter(Boolean)) {
    const [left, right] = pair.split('=');
    if (!left || !right) throw new Error(`PROOF_PACKS entry "${pair}" is not stage/kind=key@version`);
    const key = left.trim();
    const pins = map.get(key) ?? [];
    pins.push(right.trim());
    map.set(key, pins);
  }
  return map;
}

async function pinPacks(job, kinds) {
  const wanted = wantedPacks();
  if (!wanted.size) return [];
  const listed = itemsOf((await api('GET', '/api/knowledge/platform-packs')).json).map((p) => p.pin);
  if (!listed.length) {
    throw new Error('the tenant may pin no platform packs (GET /api/knowledge/platform-packs is empty)');
  }
  const missing = [...wanted.values()].flat().filter((pin) => !listed.includes(pin));
  if (missing.length) {
    throw new Error(`packs not listed for this tenant: ${missing.join(', ')} (listed: ${listed.join(', ')})`);
  }
  const changes = [];
  for (const [key, pins] of wanted) {
    const [stage, kind] = key.split('/');
    const row = kinds.rows.find((r) => r.stage === stage && r.kind === kind);
    if (!row) throw new Error(`no knowledge kind ${key} on job ${job}`);
    const current = (row.packs ?? []).map((p) => (typeof p === 'string' ? p : p.pin));
    if (current.slice().sort().join() === pins.slice().sort().join()) continue;
    await api('PUT', `/api/jobs/${job}/knowledge-kinds/${encodeURIComponent(stage)}/${encodeURIComponent(kind)}`, { packs: pins });
    changes.push(`${key} <- ${pins.join(', ')}`);
  }
  return changes;
}

async function searchKind(job, stage, kind) {
  const body = {
    job,
    stage,
    kind,
    query: probeFor(kind),
    mode: 'embed',
    top_k: PASSAGES,
    min_score: 0,
  };
  try {
    const result = await api('POST', '/api/knowledge/query', body);
    return { hits: result.json?.hits ?? [], degraded: result.json?.degraded ?? [] };
  } catch (error) {
    return { hits: [], error: error.message };
  }
}

async function main() {
  required('PROOF_TENANT');
  if (!TOKEN) throw new Error('missing required env: PROOF_SA_TOKEN (a bearer that may act in the tenant)');

  const me = (await api('GET', '/api/me')).json;
  if (!me?.tenant || me.tenant.id !== TENANT) {
    throw new Error(`GET /api/me answers tenant ${me?.tenant?.id ?? 'none'}, not ${TENANT}: check PROOF_SA_TOKEN and PROOF_TENANT`);
  }
  if (me.tenant.status !== 'active') throw new Error(`tenant ${me.tenant.name} is ${me.tenant.status}`);
  console.log(`[discover] tenant ${me.tenant.name} (${TENANT}) as ${me.sub}${me.super_admin ? ' [super_admin]' : ''}`);

  const jobs = itemsOf((await api('GET', '/api/jobs')).json);
  const job = JOB ? jobs.find((j) => j.key === JOB) : jobs[0];
  if (!job) throw new Error(`no job${JOB ? ` ${JOB}` : ''} on this tenant`);
  if (!JOB && jobs.length > 1) {
    throw new Error(`tenant has ${jobs.length} jobs; name one with PROOF_JOB (${jobs.map((j) => j.key).join(', ')})`);
  }
  console.log(`[discover] job ${job.key} (${job.label})`);

  const binding = await chooseBinding(job.key);
  const demoPage = await testSessionUrl(job.key, binding);
  console.log(
    `[discover] customer web chat ${binding.env} ${binding.label ?? ''} ${binding.external_id}` +
      `${demoPage ? ' (test page reachable)' : ''}`,
  );

  const kinds = (await api('GET', `/api/jobs/${job.key}/knowledge-kinds`)).json ?? {};
  const rows = kinds.rows ?? [];
  const applied = PROVISION ? await pinPacks(job.key, { rows }) : [];
  for (const change of applied) console.log(`[discover] pinned ${change}`);
  if (applied.length) Object.assign(kinds, (await api('GET', `/api/jobs/${job.key}/knowledge-kinds`)).json ?? {});

  const coverage = (await api('GET', `/api/jobs/${job.key}/knowledge/coverage`)).json ?? {};
  const rows2 = kinds.rows ?? rows;
  const candidates = rows2
    .filter((r) => r.required)
    .sort((a, b) => (b.packs?.length ?? 0) - (a.packs?.length ?? 0));
  if (!candidates.length) throw new Error('the job declares no required knowledge kind');

  let chosen = null;
  const tried = [];
  for (const kind of candidates) {
    const cover = (coverage.rows ?? []).find((c) => c.stage === kind.stage && c.kind === kind.kind);
    const docs = cover ? Object.values(cover.documents ?? {}).reduce((n, v) => n + v, 0) : 0;
    const packCells = cover?.platform?.length ?? 0;
    const found = await searchKind(job.key, kind.stage, kind.kind);
    const hits = found.hits.filter((h) => normalize(h.text).length > 0);
    tried.push(`${kind.stage}/${kind.kind}: ${hits.length} hit(s)${docs ? `, ${docs} doc(s)` : ''}${packCells ? `, pack` : ''}${found.error ? ` (${found.error.slice(0, 120)})` : ''}`);
    if (!hits.length) continue;
    const passage = hits.map((h) => normalize(h.text)).join(' ');
    const ask = questionsIn(hits.map((h) => h.text).join('\n'))[0];
    if (!ask) continue;
    // The expected phrase is the passage sentence the answer should repeat: the
    // longest sentence of the best hit, and its host/address if the corpus has one.
    const sentences = normalize(hits[0].text).split(SENTENCE_END).sort((a, b) => b.length - a.length);
    const expected = sentences.find((s) => words(s).length >= 5) ?? normalize(hits[0].text);
    const material = linkMaterial(passage);
    chosen = {
      stage: kind.stage,
      kind: kind.kind,
      source: (kind.packs?.length ?? 0) > 0 ? 'platform-pack' : 'tenant-store',
      document: hits[0].document ?? null,
      question: ask,
      question_source: 'corpus',
      probe: probeFor(kind.kind),
      expected: {
        phrase: expected,
        passage,
        hosts: material.hosts,
        emails: material.emails,
      },
      hits: hits.map((h) => ({
        document: h.document,
        pack: h.pack ?? null,
        layer: h.layer ?? null,
        score: h.score,
        text: normalize(h.text).slice(0, 600),
      })),
    };
    break;
  }

  console.log('[discover] knowledge probes:');
  for (const line of tried) console.log(`  - ${line}`);
  if (!chosen) {
    throw new Error(
      'no_answerable_knowledge: no required knowledge kind returned a passage with a question in it; ' +
        'the demo tenant has no corpus the proof can ask about (see the probes above)',
    );
  }

  const journey = {
    schema: 'agent-proof-journey/2',
    target: 'live',
    agent_url: API,
    api_url: API,
    edge_url: EDGE,
    tenant: TENANT,
    tenant_name: me.tenant.name,
    job: job.key,
    binding: { id: binding.id, env: binding.env, widget_key: binding.external_id },
    knowledge: chosen,
    admin: { sub: me.sub, super_admin: me.super_admin === true },
    idp: { kind: 'keycloak', issuer: env('KEYCLOAK_ISSUER', 'https://auth.nonagentic.ai/realms/agent') },
    provisioned: applied,
    discovered_at: new Date().toISOString(),
  };
  await mkdir(path.dirname(OUT), { recursive: true });
  await writeFile(OUT, `${JSON.stringify(journey, null, 2)}\n`, { mode: 0o600 });

  console.log(`[discover] question (from the corpus of ${chosen.stage}/${chosen.kind}): ${chosen.question}`);
  console.log(`[discover] expected phrase: ${chosen.expected.phrase.slice(0, 200)}`);
  console.log(
    `[discover] link material: ${chosen.expected.hosts.length} host(s), ${chosen.expected.emails.length} address(es)`,
  );
  console.log(`[discover] journey written to ${OUT}`);
}

main().catch((error) => {
  console.error(`discover failed: ${error.message}`);
  process.exit(1);
});

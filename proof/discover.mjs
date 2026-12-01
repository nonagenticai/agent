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
 * With PROOF_PROVISION=1 it also performs the idempotent product-route writes a
 * demo needs, and nothing else:
 *   - pin the platform packs named by PROOF_PACKS (no pack is named in code or docs
 *     defaults; the operator supplies the pins the tenant may search),
 *   - create a TEST customer web-chat binding when the job has none,
 *   - upload the one disclosed link fixture (`proof/fixtures/link-fixture.md`) into
 *     the `PROOF_FIXTURE_STORE` leaf and bind it to `PROOF_FIXTURE_KIND` — owner
 *     decision 2026-11-30, so AW-2 can be proven live (no corpus carries a host),
 *   - bind the tenant's `gates` provider slot to the platform Laya provider when
 *     it is unbound and `PROOF_LAYA_KEY` is supplied — owner decision 2026-11-30,
 *     so AC-1 can fire a real gate.
 * The uploaded fixture is the only knowledge write, and every write is recorded in
 * the journey. No tenant is created and no row is inserted directly.
 *
 *   PROOF_TENANT=<uuid> PROOF_SA_TOKEN=<bearer> node proof/discover.mjs
 *   PROOF_TENANT=<uuid> PROOF_SA_TOKEN=<bearer> PROOF_PROVISION=1 \
 *     PROOF_PACKS='support/policy.returns=retail/eu-consumer-law@3' node proof/discover.mjs
 *
 * Exit 0 when a journey with an answerable corpus was written; 1 otherwise.
 */
import { createHash } from 'node:crypto';
import { mkdir, readFile, writeFile } from 'node:fs/promises';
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
// PUB-1's one live write (owner decision 2026-11-30): cut and apply the release the published binding serves.
const PUBLISH = env('PROOF_PUBLISH') === '1';
const PACKS = env('PROOF_PACKS');
const OUT = env('PROOF_JOURNEY', path.join(here, '..', 'target', 'proof', 'journey.json'));
// Wide enough that a bare host anywhere in a kind's top chunk set is seen (AW-2), and that a
// question in a lower chunk is still found (AW-1).
const PASSAGES = Math.max(1, Number(env('PROOF_PASSAGES', '30')));

// The owner-approved AW-2 fixture (2026-11-30): one disclosed document, uploaded through the product's own
// knowledge route. The store and kind are operator-settable; the question, passage and host still come from the
// live retrieval, never from this file.
const FIXTURE_FILE = path.join(here, 'fixtures', 'link-fixture.md');
const FIXTURE_STORE = env('PROOF_FIXTURE_STORE', 'proof.link');
const FIXTURE_STORE_LABEL = env('PROOF_FIXTURE_STORE_LABEL', 'Proof link fixture');
// The kind must sit in a TRIAGE space's scope (slot-free, no published procedure): a kind outside one is answered
// by the qualifier's procedure instead, which is how the first live run handed over on the fixture's question.
const FIXTURE_KIND = env('PROOF_FIXTURE_KIND', 'delivery/policy.shipping');
// The owner-approved gate provisioning (2026-11-30): the platform Laya provider, bound when the tenant has none.
const LAYA_KEY = env('PROOF_LAYA_KEY');
const LAYA_URL = env('PROOF_LAYA_URL', 'https://api.nonagentic.ai/laya');
const LAYA_MODEL = env('PROOF_LAYA_MODEL', 'jev-latest');
// The message the AC-1 scenario sends to make a real gate fire; the operator supplies it.
const GATE_TEXT = env('PROOF_GATE_TEXT');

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

const SENTENCE_END = /(?<=[.?!])\s+/;

/**
 * A passage as a person reads it: HTML comments and markdown syntax dropped. A heading is closed with a period so a
 * question on the line below is still a sentence of its own (`questionsIn` requires a capitalised start).
 */
function cleanPassage(text) {
  return String(text ?? '')
    .replace(/<!--[\s\S]*?-->/g, ' ')
    .replace(/\r/g, '\n')
    .split('\n')
    .map((line) => {
      const heading = /^\s{0,3}#{1,6}\s*/.test(line);
      const clean = line
        .replace(/^\s{0,3}#{1,6}\s*/, '')
        .replace(/^\s*[-*+]\s+/, '')
        .replace(/^\s*\d+[.)]\s+/, '')
        .replace(/\*\*|__|`/g, '');
      return heading && clean ? `${clean}.` : clean;
    })
    .join('\n')
    .replace(/\s+/g, ' ')
    .trim();
}

/**
 * The corpus's own questions, in document order: a customer asked them already.
 * A markdown artefact, a URL or a table row is not a question a person asks.
 */
function questionsIn(text) {
  const cleaned = cleanPassage(text);
  return cleaned
    .split(SENTENCE_END)
    .map((s) => s.trim())
    .filter((s) => {
      if (!s.endsWith('?') || s.length < 15 || s.length > 240) return false;
      if (/https?:\/\/|www\.|\||##|\*\*/.test(s)) return false;
      return /^[A-ZÀ-Ý"'“‘]/.test(s);
    });
}

/** The sentence a question is answered by: the next one, else the passage's longest. */
function answerSentence(text, question) {
  const sentences = cleanPassage(text)
    .split(SENTENCE_END)
    .map((s) => s.trim())
    .filter((s) => s.length >= 30);
  const at = sentences.findIndex((s) => s === question);
  if (at >= 0 && sentences[at + 1]) return sentences[at + 1];
  return sentences.sort((a, b) => b.length - a.length)[0] ?? cleanPassage(text);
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

// ---- provisioning (PROOF_PROVISION only) ---------------------------------------

const sha256 = (text) => createHash('sha256').update(text).digest('hex');

/** The store tree as a flat list (`children` nests). */
function storeTree(json) {
  return Array.isArray(json) ? json : (json?.items ?? json?.stores ?? []);
}

function findStore(items, key) {
  for (const it of items ?? []) {
    if (!it || typeof it !== 'object') continue;
    if (it.key === key) return it;
    const child = findStore(it.children ?? [], key);
    if (child) return child;
  }
  return null;
}

async function uploadFixture(storeId, filename, text) {
  const form = new FormData();
  form.append('file', new Blob([text], { type: 'text/markdown' }), filename);
  form.append('language', 'en');
  const response = await fetch(`${API}/api/knowledge/stores/${storeId}/upload`, {
    method: 'POST',
    headers: { authorization: `Bearer ${TOKEN}`, 'x-active-tenant-id': TENANT },
    body: form,
    signal: AbortSignal.timeout(120_000),
  });
  const body = await response.text();
  if (![200, 201, 202].includes(response.status)) {
    throw new Error(`upload ${filename} -> ${response.status}: ${body.slice(0, 500)}`);
  }
  return body ? JSON.parse(body) : null;
}

/**
 * The one disclosed link fixture (owner decision 2026-11-30): ensure its leaf store exists in strata_rag, the
 * document is ingested, and the store is bound to `PROOF_FIXTURE_KIND`. Idempotent: a second run finds all three.
 */
async function ensureLinkFixture(job) {
  const text = await readFile(FIXTURE_FILE, 'utf8');
  const hash = sha256(text);
  let store = findStore(storeTree((await api('GET', '/api/knowledge/stores')).json), FIXTURE_STORE);
  if (!store) {
    store = (
      await api('POST', '/api/knowledge/stores', {
        key: FIXTURE_STORE,
        label: FIXTURE_STORE_LABEL,
        kind: 'leaf',
      })
    ).json;
    console.log(`[discover] created the link fixture store ${FIXTURE_STORE}`);
  }
  if (!store?.strata_store_id) {
    await api('POST', '/api/knowledge/stores/ensure', {}).catch((e) => {
      if (!String(e.message).includes('provisioning_in_flight')) throw e;
    });
    const deadline = Date.now() + 120_000;
    while (!store?.strata_store_id && Date.now() < deadline) {
      await new Promise((resolve) => setTimeout(resolve, 3000));
      store = findStore(storeTree((await api('GET', '/api/knowledge/stores')).json), FIXTURE_STORE);
    }
    if (!store?.strata_store_id) {
      throw new Error(`the fixture store ${FIXTURE_STORE} is not bound in strata_rag`);
    }
  }
  const documents = () =>
    api('GET', `/api/knowledge/stores/${store.id}/documents?limit=50`).then((r) => itemsOf(r.json));
  const wanted = (docs) =>
    docs.find((d) => d.source === 'link-fixture.md' || d.title === 'link-fixture') ?? null;
  let doc = wanted(await documents());
  if (!doc) {
    await uploadFixture(store.id, 'link-fixture.md', text);
    const deadline = Date.now() + 120_000;
    while (!doc && Date.now() < deadline) {
      await new Promise((resolve) => setTimeout(resolve, 3000));
      doc = wanted(await documents());
    }
    if (!doc) throw new Error('the link fixture was uploaded but never appeared in the store');
  }
  console.log(`[discover] link fixture ${FIXTURE_STORE}: ${doc ? 'present' : 'missing'} (sha256 ${hash.slice(0, 12)}…)`);
  const [stage, kind] = FIXTURE_KIND.split('/');
  if (!stage || !kind) throw new Error(`PROOF_FIXTURE_KIND ${FIXTURE_KIND} is not <stage>/<kind>`);
  const row = ((await api('GET', `/api/jobs/${job}/knowledge-kinds`)).json?.rows ?? []).find(
    (r) => r.stage === stage && r.kind === kind,
  );
  if (!row) throw new Error(`the fixture kind ${FIXTURE_KIND} is not a knowledge kind of ${job}`);
  if (row.store !== FIXTURE_STORE) {
    await api(
      'PUT',
      `/api/jobs/${job}/knowledge-kinds/${encodeURIComponent(stage)}/${encodeURIComponent(kind)}`,
      { store: FIXTURE_STORE },
    );
    console.log(`[discover] bound ${FIXTURE_STORE} to ${FIXTURE_KIND}`);
  }
  return {
    store: FIXTURE_STORE,
    store_id: store.id,
    kind: { stage, kind },
    document: doc?.id ?? null,
    title: doc?.title ?? null,
    sha256: hash,
    text,
  };
}

/**
 * Bind the tenant's `gates` provider slot (owner decision 2026-11-30). Gates have no inference-router fallback:
 * with no Laya provider bound, every gate question is skipped and no gate can fire. The key is operator-supplied
 * (`PROOF_LAYA_KEY`), sent once and never logged.
 */
async function ensureGatesProvider() {
  const uses = (await api('GET', '/api/providers')).json?.uses ?? [];
  const bound = uses.find((u) => u.use === 'gates' && u.provider_id);
  if (bound) return { bound: true, provider_id: bound.provider_id, model: bound.model, created: false };
  if (!PROVISION || !LAYA_KEY) {
    console.log('[discover] gates are unbound and PROOF_LAYA_KEY is not supplied: no gate can fire');
    return { bound: false, reason: 'no Laya provider bound' };
  }
  const providers = itemsOf((await api('GET', '/api/providers')).json?.providers);
  let provider = providers.find((p) => p.kind === 'laya' && p.base_url === LAYA_URL);
  let created = false;
  if (!provider) {
    provider = (
      await api('POST', '/api/providers', {
        name: 'Laya gates (platform)',
        kind: 'laya',
        base_url: LAYA_URL,
        models: [LAYA_MODEL],
        secret: LAYA_KEY,
      })
    ).json;
    created = true;
    console.log(`[discover] created the Laya gates provider ${provider.id}`);
  }
  await api('PUT', '/api/providers/uses/gates', { provider_id: provider.id, model: LAYA_MODEL });
  console.log(`[discover] bound gates -> ${provider.id} (${LAYA_MODEL})`);
  return { bound: true, provider_id: provider.id, model: LAYA_MODEL, created };
}

// ---- steps --------------------------------------------------------------------

async function chooseBinding(job) {
  const list = itemsOf((await api('GET', `/api/jobs/${job}/channel-bindings`)).json);
  const chat = list.filter(
    (b) => b.kind === 'web_chat' && b.side === 'customer' && b.enabled !== false,
  );
  const test = chat.find((b) => b.env === 'test');
  // The proof's corpus lives in the DRAFT (a pinned pack, the tenant's own store):
  // only a TEST binding answers from it. A published binding answers from the
  // release, so it is used only when no draft answer is needed.
  if (test) return test;
  if (!PROVISION) {
    const prod = chat.find((b) => b.env === 'prod');
    if (prod) return prod;
    throw new Error(
      `job ${job} has no enabled customer web-chat binding; re-run with PROOF_PROVISION=1 to create its TEST binding`,
    );
  }
  const created = await api('POST', `/api/jobs/${job}/channel-bindings`, {
    kind: 'web_chat',
    side: 'customer',
    label: 'Proof website chat',
    // The demo page opens as an anonymous visitor (identity off, the default) and
    // automation cannot answer Turnstile, so the only setting the proof needs is off.
    settings: { turnstile: { mode: 'off' } },
  });
  const binding = created.json;
  console.log(`[discover] created ${binding.env} web-chat binding ${binding.external_id}`);
  return binding;
}

/**
 * The job's PUBLISHED customer web-chat binding, when it has one. PUB-1 proves the released design through it:
 * unlike the TEST binding it answers from the applied release, not from the job's draft. The binding env is `prod`
 * in the current product (`published` accepted for older stores).
 */
async function choosePublished(job) {
  const list = itemsOf((await api('GET', `/api/jobs/${job}/channel-bindings`)).json);
  return (
    list.find(
      (b) =>
        b.kind === 'web_chat' &&
        b.side === 'customer' &&
        b.enabled !== false &&
        (b.env === 'prod' || b.env === 'published'),
    ) ?? null
  );
}

/**
 * PUB-1's provisioning (`PROOF_PUBLISH=1`, owner decision 2026-11-30): make the published binding serve the
 * current draft by cutting a release that adopts every newer template tag (the proof's pinned packs generate
 * those tags) and applying it. Idempotent: when the draft already matches the current release nothing is cut.
 * A refusal (a readiness blocker) is RECORDED and returned, never worked around.
 */
async function publishRelease(job) {
  const target = (await api('GET', `/api/jobs/${job}/target`)).json ?? {};
  const status = (await api('GET', `/api/jobs/${job}/releases/status`)).json ?? {};
  // `adopt_pins` on the release route is the family (layer) names to move to their newest tag; the route derives
  // the version itself from `latest_tags`. Sending {layer, version} maps is a 400 invalid_body.
  const adopt = (status.newer_pins ?? []).map((p) => p.layer);
  if (!status.base_changed && !(status.draft_count > 0) && !adopt.length) {
    console.log('[discover] the draft already matches the current release: no cut');
    return { skipped: 'draft_matches_current', status: { base_changed: false, draft_count: 0 } };
  }
  const body = {
    apply: true,
    selection_seen_at: target.selection_updated_at ?? null,
    ...(adopt.length ? { adopt_pins: adopt } : {}),
  };
  const cut = await api('POST', `/api/jobs/${job}/releases`, body, {
    accept: [200, 201, 202, 204, 409, 422, 404],
  });
  if (cut.status >= 400) {
    console.log(`[discover] release not cut (${cut.status}): ${String(cut.text).slice(0, 300)}`);
    return { blocked: cut.json ?? { status: cut.status }, status };
  }
  // Migration 0259: the cut is a durable background job — 202 with a cut id, compiled out of the request (it used to
  // exceed Cloudflare's 100 s origin cap through the edge). Poll to the terminal state; a sync build (201 with the
  // release) is still read as before so an older deployment can run this same harness.
  let outcome = cut.json ?? {};
  if (cut.json?.cut?.id) {
    const started = Date.now();
    for (;;) {
      const poll = await api('GET', `/api/jobs/${job}/releases/cuts/${cut.json.cut.id}`, undefined, {
        accept: [200, 404],
      });
      const state = poll.json ?? {};
      if (poll.status === 404) {
        outcome = { failed: { code: 'cut_not_found', message: 'the cut disappeared' } };
        break;
      }
      console.log(`[discover] cut ${cut.json.cut.id} ${state.state}${state.phase ? ` (${state.phase})` : ''} after ${Math.round((Date.now() - started) / 1000)} s`);
      if (state.state === 'succeeded') {
        outcome = state.result ?? {};
        outcome.cache_source = state.cache_source ?? null;
        break;
      }
      if (state.state === 'failed') {
        outcome = { failed: state.error ?? { code: 'cut_failed' }, cache_source: state.cache_source ?? null };
        break;
      }
      await new Promise((r) => setTimeout(r, 2000));
    }
  }
  if (outcome.failed) {
    console.log(`[discover] release refused: ${JSON.stringify(outcome.failed).slice(0, 300)}`);
    return { blocked: outcome.failed, status };
  }
  const release = outcome.release ?? null;
  const out = {
    release_id: release?.id ?? outcome.release_id ?? null,
    created: outcome.created === true,
    applied: outcome.applied === true,
    adopt_pins: adopt.length,
    cut_state: outcome.cache_source === undefined ? 'sync' : 'async',
  };
  if (out.cut_state === 'async') out.cache_source = outcome.cache_source;
  if (!out.applied && out.release_id) {
    const a = await api('POST', `/api/jobs/${job}/releases/${out.release_id}/apply`, undefined, {
      accept: [200, 201, 202, 204, 409, 422],
    });
    out.apply_status = a.status;
    out.applied = a.json?.applied === true;
    if (a.status >= 400) out.blocked = a.json ?? { status: a.status };
  }
  if (out.applied) console.log(`[discover] release ${out.release_id} cut and applied (adopted ${out.adopt_pins} pin(s))`);
  else console.log(`[discover] release ${out.release_id} not applied: ${JSON.stringify(out.blocked ?? {}).slice(0, 300)}`);
  return out;
}

/**
 * The binding's own durable limits (`settings.limits`, each 1..1000). A proof run
 * opens one session per webchat scenario from one client IP, which the default
 * per-IP hour budget refuses after a few attempts — retried runs then fail on the
 * guard rather than on the product. Only the proof's TEST binding is relaxed; the
 * published demo binding keeps the platform defaults.
 */
async function ensureLimits(job, binding) {
  if (binding.env !== 'test' || !PROVISION) return [];
  const wanted = { sessions_per_ip_hour: 200, msgs_per_ip_10m: 200, msgs_per_minute: 120 };
  const have = binding.settings?.limits ?? {};
  const missing = Object.entries(wanted).filter(([k, v]) => have[k] !== v);
  if (!missing.length) return [];
  await api('PUT', `/api/jobs/${job}/channel-bindings/${binding.id}`, { settings: { limits: wanted } });
  return [`${binding.label ?? binding.id}: ${missing.map(([k, v]) => `${k}=${v}`).join(', ')}`];
}

/**
 * A TEST binding answers from the job's DRAFT, which is where the proof's corpus
 * lives (a pinned pack, the tenant's own store). The edge serves its demo page like
 * any other binding's; identity stays off, so no assertion has to be minted.
 */
async function demoPage(binding) {
  return `${EDGE}/webchat/demo?key=${encodeURIComponent(binding.external_id)}`;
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

async function searchKind(job, stage, kind, query = probeFor(kind)) {
  const body = {
    job,
    stage,
    kind,
    query,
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
  const relaxed = await ensureLimits(job.key, binding);
  for (const line of relaxed) console.log(`[discover] relaxed the proof binding's limits: ${line}`);
  console.log(
    `[discover] customer web chat ${binding.env} ${binding.label ?? ''} ${binding.external_id} ` +
      `(answers from the ${binding.env === 'test' ? 'draft' : 'published release'})`,
  );
  // PUB-1: the published binding serves the applied release, not the draft. The cut (PROOF_PUBLISH) happens
  // after the provisioning writes below, so it adopts the tags those writes generate.
  const published = await choosePublished(job.key);
  if (published) {
    console.log(
      `[discover] published customer web chat ${published.label ?? ''} ${published.external_id} ` +
        `(answers from the applied release)`,
    );
  } else {
    console.log('[discover] no published customer web-chat binding: PUB-1 cannot be covered');
  }

  const kinds = (await api('GET', `/api/jobs/${job.key}/knowledge-kinds`)).json ?? {};
  const rows = kinds.rows ?? [];
  const applied = PROVISION ? await pinPacks(job.key, { rows }) : [];
  for (const change of applied) console.log(`[discover] pinned ${change}`);
  if (applied.length) Object.assign(kinds, (await api('GET', `/api/jobs/${job.key}/knowledge-kinds`)).json ?? {});

  // Owner-approved provisioning (2026-11-30): the disclosed link fixture and the gates provider. Both are
  // idempotent; every write is recorded in the journey.
  const fixture = PROVISION ? await ensureLinkFixture(job.key) : null;
  const gates = await ensureGatesProvider();
  // After the provisioning writes (they generate the newer tags the cut adopts) and before the journey is written.
  const publishedRelease = PUBLISH ? await publishRelease(job.key) : null;

  // KT-1: the design's required knowledge kinds and whether each resolves (the tenant's own store or a live pack).
  // The proof gates on it, so a demo tenant whose own-data kinds are unfed cannot read as green.
  const journeyKinds = (await api('GET', `/api/jobs/${job.key}/journey`)).json?.knowledge_kinds ?? [];
  const kindsState = journeyKinds.map((k) => ({
    stage: k.stage,
    kind: k.kind,
    required: k.required === true,
    store: k.store ?? null,
    present: k.present === true,
  }));
  const coverage = (await api('GET', `/api/jobs/${job.key}/knowledge/coverage`)).json ?? {};
  const rows2 = kinds.rows ?? rows;
  const candidates = rows2
    .filter((r) => r.required)
    .sort((a, b) => (b.packs?.length ?? 0) - (a.packs?.length ?? 0));
  if (!candidates.length) throw new Error('the job declares no required knowledge kind');

  const probes = [];
  for (const kind of candidates) {
    const cover = (coverage.rows ?? []).find((c) => c.stage === kind.stage && c.kind === kind.kind);
    const docs = cover ? Object.values(cover.documents ?? {}).reduce((n, v) => n + v, 0) : 0;
    const packCells = cover?.platform?.length ?? 0;
    const found = await searchKind(job.key, kind.stage, kind.kind);
    const hits = found.hits.filter((h) => normalize(h.text).length > 0);
    probes.push({ kind, hits, docs, packCells, error: found.error });
    const note = found.error ? ` (${found.error.slice(0, 120)})` : '';
    console.log(`  - ${kind.stage}/${kind.kind}: ${hits.length} hit(s)${docs ? `, ${docs} doc(s)` : ''}${packCells ? ', pack' : ''}${note}`);
  }

  const hitsOf = (probe) =>
    probe.hits.map((h) => ({
      document: h.document,
      pack: h.pack ?? null,
      layer: h.layer ?? null,
      score: h.score,
      text: cleanPassage(h.text).slice(0, 600),
    }));
  const entryFor = (
    probe,
    question,
    material,
    expected,
    document = probe.hits[0]?.document ?? null,
    source = null,
  ) => ({
    stage: probe.kind.stage,
    kind: probe.kind.kind,
    source: source ?? ((probe.kind.packs?.length ?? 0) > 0 ? 'platform-pack' : 'tenant-store'),
    document,
    question,
    question_source: 'corpus',
    probe: probeFor(probe.kind.kind),
    expected: { phrase: expected, passage: material.passage, hosts: material.hosts, emails: material.emails },
    hits: hitsOf(probe),
  });

  // AW-1 wants a question the corpus answers; AW-2 wants a passage with a bare
  // host to linkify. They need not be the same kind, and either may be absent —
  // absence is recorded, never invented. A question is only chosen when its own
  // retrieval reaches the answer step's floor (`builtin::MIN_HIT_SCORE`), so the
  // proof never asks the triage a question it cannot route.
  const ANSWER_FLOOR = 0.35;
  let chosen = null;
  let link = null;
  // AW-2 pairs a host with a question in the SAME hit: joining every hit's text would let a host in one chunk and a
  // question in another form a link question no single passage answers.
  async function linkFrom(probe, hit) {
    const text = cleanPassage(hit.text);
    const material = { ...linkMaterial(text), passage: text };
    if (!material.hosts.length) return null;
    const [question] = questionsIn(hit.text);
    if (!question) return null;
    const rescored = await searchKind(job.key, probe.kind.stage, probe.kind.kind, question);
    const scores = rescored.hits.map((h) => Number(h.score)).filter(Number.isFinite);
    const best = scores.length ? Math.max(...scores) : -Infinity;
    if (best < ANSWER_FLOOR) return null;
    const entry = entryFor(
      probe,
      question,
      material,
      answerSentence(hit.text, question),
      hit.document ?? null,
      hit.pack ? 'platform-pack' : 'tenant-store',
    );
    entry.score = best;
    return entry;
  }
  for (const probe of probes) {
    if (!probe.hits.length) continue;
    const passage = probe.hits.map((h) => cleanPassage(h.text)).join(' ');
    const material = { ...linkMaterial(passage), passage };
    const questions = probe.hits.flatMap((h) => questionsIn(h.text));
    if (!chosen) {
      for (const question of questions.slice(0, 5)) {
        const rescored = await searchKind(job.key, probe.kind.stage, probe.kind.kind, question);
        const scores = rescored.hits.map((h) => Number(h.score)).filter(Number.isFinite);
        const best = scores.length ? Math.max(...scores) : -Infinity;
        if (best < ANSWER_FLOOR) {
          console.log(
            `  - not answerable at the ${ANSWER_FLOOR} floor (${best.toFixed(3)}): ${question.slice(0, 90)}`,
          );
          continue;
        }
        const from =
          probe.hits.find((h) => cleanPassage(h.text).includes(question)) ?? probe.hits[0];
        const answer = answerSentence(from.text, question);
        chosen = entryFor(probe, question, material, answer);
        chosen.score = best;
        break;
      }
    }
    if (!link) {
      for (const hit of probe.hits) {
        link = await linkFrom(probe, hit);
        if (link) break;
      }
    }
  }

  // The fixture kind's own probe word need not rank the fixture (it is one document among a pack's chunks), so
  // re-query that kind with the fixture's own question. Read-only when nothing was provisioned: the document may
  // simply not be there, and then the host is absent for the corpus reason, never invented.
  if (!link) {
    const [stage, kind] = FIXTURE_KIND.split('/');
    const text = await readFile(FIXTURE_FILE, 'utf8').catch(() => '');
    if (stage && kind) {
      const question = questionsIn(text)[0] ?? probeFor(kind);
      const found = await searchKind(job.key, stage, kind, question);
      const probe = { kind: { stage, kind, packs: [] }, hits: found.hits };
      for (const hit of probe.hits) {
        link = await linkFrom(probe, hit);
        if (link) break;
      }
    }
  }

  if (!chosen) {
    throw new Error(
      'no_answerable_knowledge: no required knowledge kind returned a passage with a question in it; ' +
        'the demo tenant has no corpus the proof can ask about (see the probes above)',
    );
  }
  if (!link) {
    console.log('[discover] no passage in the corpus carries a bare host: AW-2 will be recorded not_covered');
  }

  const journey = {
    schema: 'agent-proof-journey/3',
    target: 'live',
    agent_url: API,
    api_url: API,
    edge_url: EDGE,
    tenant: TENANT,
    tenant_name: me.tenant.name,
    job: job.key,
    binding: { id: binding.id, env: binding.env, widget_key: binding.external_id },
    demo_page: await demoPage(binding),
    published: published
      ? {
          id: published.id,
          env: published.env,
          widget_key: published.external_id,
          demo_page: `${EDGE}/webchat/demo?key=${encodeURIComponent(published.external_id)}`,
        }
      : null,
    published_release: publishedRelease,
    knowledge: chosen,
    knowledge_kinds: kindsState,
    link,
    link_fixture: fixture
      ? {
          store: fixture.store,
          kind: fixture.kind,
          document: fixture.document,
          title: fixture.title,
          sha256: fixture.sha256,
        }
      : null,
    gates,
    gate_message: GATE_TEXT || null,
    admin: { sub: me.sub, super_admin: me.super_admin === true },
    idp: { kind: 'keycloak', issuer: env('KEYCLOAK_ISSUER', 'https://auth.nonagentic.ai/realms/agent') },
    provisioned: applied,
    discovered_at: new Date().toISOString(),
  };
  await mkdir(path.dirname(OUT), { recursive: true });
  await writeFile(OUT, `${JSON.stringify(journey, null, 2)}\n`, { mode: 0o600 });

  console.log(
    `[discover] question (from the corpus of ${chosen.stage}/${chosen.kind}, score ${chosen.score?.toFixed(3) ?? 'n/a'}): ${chosen.question}`,
  );
  console.log(`[discover] expected phrase: ${chosen.expected.phrase.slice(0, 200)}`);
  console.log(
    `[discover] link question: ${link ? `${link.question} (${link.expected.hosts.length} host(s), ${link.expected.emails.length} address(es))` : 'none — the corpus carries no bare host'}`,
  );
  console.log(
    `[discover] gates: ${gates.bound ? `bound (${gates.model ?? 'model from the binding'})` : (gates.reason ?? 'unbound')}`,
  );
  if (fixture) {
    console.log(`[discover] link fixture ${fixture.store} -> ${FIXTURE_KIND} (sha256 ${fixture.sha256.slice(0, 12)}…)`);
  }
  console.log(`[discover] journey written to ${OUT}`);
}

main().catch((error) => {
  console.error(`discover failed: ${error.message}`);
  process.exit(1);
});

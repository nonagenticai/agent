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
 *   GET  /api/jobs/{job}/context-spaces           the design's slot-free knowledge spaces
 *   GET  /api/jobs/{job}/procedures               published tenant procedures (a space they serve is not slot-free)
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

const SENTENCE_END = /(?<=[.?!])\s+/;

/** A passage as a person reads it: markdown headings, bullets and emphasis dropped. */
function cleanPassage(text) {
  return String(text ?? '')
    .replace(/\r/g, '\n')
    .split('\n')
    .map((line) =>
      line
        .replace(/^\s{0,3}#{1,6}\s*/, '')
        .replace(/^\s*[-*+]\s+/, '')
        .replace(/^\s*\d+[.)]\s+/, '')
        .replace(/\*\*|__|`/g, ''),
    )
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

/**
 * The spaces the knowledge triage can route to (`turn/knowledge_triage.rs`): no slots, knowledge kinds, and no
 * procedure that would run instead of the static knowledge plan. The built-in mapping (`procedure_for_space`) is a
 * platform fact mirrored here; a tenant-published procedure for the space is read from the product.
 */
const BUILTIN_PROCEDURE_SPACES = new Set([
  'returns',
  'warranty',
  'order_status',
  'delivery_problem',
  'refunds',
  'track_parcel',
]);

async function triageSpaces(job) {
  let spaces = [];
  try {
    spaces = itemsOf((await api('GET', `/api/jobs/${job}/context-spaces`)).json);
  } catch (error) {
    console.log(`[discover] context spaces unreadable (${error.message.slice(0, 120)}): discovery falls back to every required kind`);
    return [];
  }
  let tenantServiced = new Set();
  try {
    const rows = itemsOf((await api('GET', `/api/jobs/${job}/procedures`)).json);
    tenantServiced = new Set(
      rows
        .filter((p) => (p.version?.status ?? p.status) === 'PUBLISHED')
        .map((p) => p.version?.context_space ?? p.context_space)
        .filter(Boolean),
    );
  } catch {
    // without the list, a published procedure is a possible (not a known) shadow: the run's own verdict decides
  }
  return spaces.filter((s) => {
    const key = String(s.key ?? '');
    if (!Array.isArray(s.slots) || s.slots.length !== 0) return false;
    if (!(s.knowledge_kinds ?? []).length) return false;
    if (tenantServiced.has(key)) return false;
    return !BUILTIN_PROCEDURE_SPACES.has(key.split(':').pop());
  });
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

  const kinds = (await api('GET', `/api/jobs/${job.key}/knowledge-kinds`)).json ?? {};
  const rows = kinds.rows ?? [];
  const applied = PROVISION ? await pinPacks(job.key, { rows }) : [];
  for (const change of applied) console.log(`[discover] pinned ${change}`);
  if (applied.length) Object.assign(kinds, (await api('GET', `/api/jobs/${job.key}/knowledge-kinds`)).json ?? {});

  const triage = await triageSpaces(job.key);
  if (triage.length) {
    console.log(`[discover] knowledge triage space(s): ${triage.map((s) => s.key).join(', ')}`);
  } else {
    // GET context-spaces reads the LIVE release; a TEST binding answers from the DRAFT, whose
    // spaces this route does not show. Absence here is not absence at runtime.
    console.log(
      '[discover] the live release names no slot-free knowledge space; the TEST binding answers from the draft (triage space unread here)',
    );
  }
  const triageKinds = new Set(triage.flatMap((s) => s.knowledge_kinds ?? []));

  const coverage = (await api('GET', `/api/jobs/${job.key}/knowledge/coverage`)).json ?? {};
  const rows2 = kinds.rows ?? rows;
  // a question from a triage space's kind is one the triage will actually route; the rest stay as fallbacks
  const candidates = rows2
    .filter((r) => r.required)
    .sort(
      (a, b) =>
        Number(triageKinds.has(b.kind)) - Number(triageKinds.has(a.kind)) ||
        (b.packs?.length ?? 0) - (a.packs?.length ?? 0),
    );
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

  const entryFor = (probe, question, material, expected) => ({
    stage: probe.kind.stage,
    kind: probe.kind.kind,
    source: (probe.kind.packs?.length ?? 0) > 0 ? 'platform-pack' : 'tenant-store',
    document: probe.hits[0].document ?? null,
    question,
    question_source: 'corpus',
    probe: probeFor(probe.kind.kind),
    expected: { phrase: expected, passage: material.passage, hosts: material.hosts, emails: material.emails },
    hits: probe.hits.map((h) => ({
      document: h.document,
      pack: h.pack ?? null,
      layer: h.layer ?? null,
      score: h.score,
      text: cleanPassage(h.text).slice(0, 600),
    })),
  });

  // AW-1 wants a question the corpus answers; AW-2 wants a passage with a bare
  // host to linkify. They need not be the same kind, and either may be absent —
  // absence is recorded, never invented. A question is only chosen when its own
  // retrieval reaches the answer step's floor (`builtin::MIN_HIT_SCORE`), so the
  // proof never asks the triage a question it cannot route.
  const ANSWER_FLOOR = 0.35;
  let chosen = null;
  let link = null;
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
    if (!link && material.hosts.length && questions.length) {
      link = entryFor(probe, questions[0], material, answerSentence(probe.hits[0].text, questions[0]));
    }
  }

  if (!chosen) {
    throw new Error(
      'no_answerable_knowledge: no required knowledge kind returned a passage with a question in it; ' +
        'the demo tenant has no corpus the proof can ask about (see the probes above)',
    );
  }
  chosen.triage_space =
    triage.find((s) => (s.knowledge_kinds ?? []).includes(chosen.kind))?.key ?? null;
  if (!chosen.triage_space) {
    console.log(
      '[discover] the triage space is unread from the live release; the TEST binding\'s draft decides the route at run time',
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
    knowledge: chosen,
    triage_spaces: triage.map((s) => s.key),
    link,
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
  console.log(`[discover] journey written to ${OUT}`);
}

main().catch((error) => {
  console.error(`discover failed: ${error.message}`);
  process.exit(1);
});

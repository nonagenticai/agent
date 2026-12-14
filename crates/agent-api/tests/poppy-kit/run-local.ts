// Run the official Poppy validator's LIVE checks against the Rust `agent-api` on this machine.
// Manual, never CI: it binds :443 and starts an agent-api process.
//
//   DATABASE_URL=postgres://…/agent_kit REDIS_URL=redis://127.0.0.1:6379 \
//     bun crates/agent-api/tests/poppy-kit/run-local.ts <workdir> [foundation|interfaces]
//
// Re-authored for `agent` from chat-bridge's harness at the startup seam only; `schemas/` and
// `validate/` remain the vendored upstream kit (see README.md) and are never edited.
//
// Differences from the chat-bridge harness:
//   - SERVICE_CMD (default `target/debug/agent-api`) replaces the Bun source process; agent-api
//     migrates itself at boot from MIGRATE_DATABASE_URL (defaults to DATABASE_URL), so there is no
//     migrate step and no `proto` switch;
//   - the identity variables are dummy values (the kit never signs a Keycloak token);
//   - `POPPY_CLIENT_CA_FILE` trusts the proxy's self-signed certificate for the one allow-listed
//     host (`POPPY_ALLOW_INSECURE_CLIENT_HOSTS`), both LOCAL TESTS ONLY;
//   - no conversation driver: agent's Poppy client script is not ported yet, so a live answer is
//     checked by the validator's own milestones, not by a second script.
import { existsSync, readFileSync } from 'node:fs';
import { join, resolve } from 'node:path';

const [workArg, milestoneArg] = process.argv.slice(2);
if (!workArg || !process.env.DATABASE_URL) {
  console.error(
    'usage: DATABASE_URL=<test db> REDIS_URL=<redis> bun crates/agent-api/tests/poppy-kit/run-local.ts <workdir> [foundation|interfaces]',
  );
  process.exit(2);
}
if (!/test|scratch|_ci|kit/.test(process.env.DATABASE_URL)) {
  throw new Error('DATABASE_URL must name a test database');
}
const work = resolve(workArg);
const repo = resolve(import.meta.dir, '..', '..', '..', '..');
const validator = join(import.meta.dir, 'validate', 'index.ts');
const HOST = 'poppy.localhost';
const PORT = 45240;
const cert = join(work, 'tls-cert.pem');
const key = join(work, 'tls-key.pem');
const service = process.env.SERVICE_CMD ?? join(repo, 'target', 'debug', 'agent-api');

if (!existsSync(cert)) {
  const r = Bun.spawnSync(
    [
      'openssl', 'req', '-x509', '-newkey', 'ec', '-pkeyopt', 'ec_paramgen_curve:prime256v1',
      '-nodes', '-keyout', key, '-out', cert, '-days', '2', '-subj', `/CN=${HOST}`,
      // serverAuth is required: the Apple platform verifier behind reqwest's rustls refuses a leaf
      // without it (EkuError), even when the certificate is supplied as its own root.
      '-addext', `subjectAltName=DNS:${HOST}`, '-addext', 'basicConstraints=critical,CA:TRUE',
      '-addext', 'extendedKeyUsage=serverAuth',
    ],
    { stdout: 'ignore', stderr: 'pipe' },
  );
  if (r.exitCode !== 0) throw new Error(r.stderr.toString());
}

const env: Record<string, string> = {
  ...(process.env as Record<string, string>),
  PORT: String(PORT),
  METRICS_BIND: '127.0.0.1:9099',
  LOG_FORMAT: 'pretty',
  AGENT_PUBLIC_URL: `https://${HOST}`,
  KEYCLOAK_ISSUER: `https://${HOST}/keycloak/realms/portal`,
  KEYCLOAK_AUDIENCE: 'agent',
  KEYCLOAK_CLIENT_ID: 'agent',
  KEYCLOAK_ADMIN_TOKEN_URL: `https://${HOST}/keycloak/token`,
  KEYCLOAK_ADMIN_CLIENT_ID: 'agent-admin',
  KEYCLOAK_ADMIN_CLIENT_SECRET: 'kit-secret',
  KEYCLOAK_ADMIN_API_URL: `https://${HOST}/keycloak/admin/realms/portal`,
  AGENT_KC_CLIENT_UUID: 'cid-agent',
  LICENSES_ADMIN_TOKEN_URL: `https://${HOST}/keycloak/token`,
  LICENSES_ADMIN_CLIENT_ID: 'agent-licenses-admin',
  LICENSES_ADMIN_CLIENT_SECRET: 'kit-secret',
  LICENSES_ADMIN_URL: `https://${HOST}/licences`,
  // A 32-byte base64 key (test value only).
  LICENSE_TOKEN_ENC_KEY: Buffer.alloc(32, 7).toString('base64'),
  POPPY_PUBLIC_BASE_URL: `https://${HOST}`,
  POPPY_ALLOW_INSECURE_CLIENT_HOSTS: HOST,
  POPPY_CLIENT_CA_FILE: cert,
  POPPY_VALIDATOR_ALLOW_PRIVATE: '1',
  // The kit refuses loopback unless told it is a local test deployment.
  NODE_EXTRA_CA_CERTS: cert,
};
env.MIGRATE_DATABASE_URL = env.MIGRATE_DATABASE_URL ?? env.DATABASE_URL;
env.REDIS_URL = env.REDIS_URL ?? 'redis://127.0.0.1:6379';

const run = async (args: string[], cwd = repo, extraEnv: Record<string, string> = {}): Promise<number> =>
  Bun.spawn(args, { cwd, env: { ...env, ...extraEnv }, stdout: 'inherit', stderr: 'inherit' }).exited;

if (!existsSync(service)) {
  throw new Error(`${service} does not exist; build it first (cargo-guard on m4, or preflight's artifact)`);
}
// ASYNC spawn, never spawnSync: the proxy lives on THIS event loop.
const api = Bun.spawn([service], { cwd: repo, env, stdout: 'ignore', stderr: 'inherit' });
let proxy: ReturnType<typeof Bun.serve> | null = null;
let exit = 1;
try {
  let up = false;
  for (let i = 0; i < 100; i++) {
    try {
      if ((await fetch(`http://127.0.0.1:${PORT}/ready`)).ok) {
        up = true;
        break;
      }
    } catch {
      /* not up yet */
    }
    await Bun.sleep(200);
  }
  if (!up) throw new Error('agent-api did not become healthy; see its stderr');

  proxy = Bun.serve({
    // All interfaces: macOS lets an unprivileged process bind :443 only on the wildcard address.
    port: 443,
    hostname: '::',
    tls: { cert: Bun.file(cert), key: Bun.file(key) },
    idleTimeout: 0,
    async fetch(req) {
      const u = new URL(req.url);
      if (u.pathname === '/kit-agent/agent.json' || u.pathname === '/kit-agent/jwks.json') {
        const f = join(work, '.poppy', u.pathname.slice('/kit-agent/'.length));
        if (!existsSync(f)) return new Response('missing', { status: 404 });
        return new Response(readFileSync(f), { headers: { 'content-type': 'application/json' } });
      }
      const headers = new Headers();
      for (const name of [
        'accept', 'content-type', 'poppy-session', 'poppy-version', 'last-event-id',
        'authorization', 'user-agent', 'cf-connecting-ip', 'x-forwarded-for',
      ]) {
        const v = req.headers.get(name);
        if (v !== null) headers.set(name, v);
      }
      return fetch(`http://127.0.0.1:${PORT}${u.pathname}${u.search}`, {
        method: req.method,
        headers,
        ...(req.method === 'GET' || req.method === 'HEAD' ? {} : { body: await req.arrayBuffer() }),
        redirect: 'manual',
      });
    },
  });

  const node = ['node', validator];
  if (!existsSync(join(work, '.poppy', 'private-key.jwk'))) {
    await run([...node, 'keygen', '--base-url', `https://${HOST}/kit-agent`], work);
  }
  console.log('\n===== survey =====');
  await run([...node, 'survey', `https://${HOST}`], work);
  const milestones = milestoneArg ? [milestoneArg] : ['foundation', 'interfaces'];
  exit = 0;
  for (const m of milestones) {
    console.log(`\n===== check --milestone ${m} =====`);
    const code = await run([...node, 'check', `https://${HOST}`, '--milestone', m], work);
    console.log(`(exit ${code})`);
    if (code !== 0) exit = code;
  }
} finally {
  proxy?.stop(true);
  api.kill();
  await api.exited;
}
process.exit(exit);

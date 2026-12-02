/**
 * Capture a real Keycloak access token for a person by driving the app's own
 * sign-in (the same real form the console scenario uses), and print it on stdout.
 *
 * The proof takes bearers, not passwords: `PROOF_SA_TOKEN` is the super_admin
 * bearer the invite needs, `PROOF_TA_TOKEN` is the demo tenant admin's bearer the
 * provisioning steps need. Tokens live 300 s, so capture them immediately before
 * the run. Credentials come from the environment only; nothing is written to disk.
 *
 *   AGENT_URL=https://agent.nonagentic.ai \
 *   PROOF_LOGIN_EMAIL=... PROOF_LOGIN_PASSWORD=... node proof/login-token.mjs
 *
 * Playwright is the one in web/node_modules (the same install the web e2e uses);
 * the app keeps its tokens in memory (keycloak-js), so the token is read from the
 * token endpoint's own response during the sign-in redirect — never from storage.
 */

import { createRequire } from 'node:module';
import { fileURLToPath } from 'node:url';
import path from 'node:path';

const env = (name) => process.env[name]?.trim() ?? '';
const AGENT_URL = env('AGENT_URL') || 'https://agent.nonagentic.ai';
const EMAIL = env('PROOF_LOGIN_EMAIL');
const PASSWORD = env('PROOF_LOGIN_PASSWORD');
const NO_SANDBOX = env('PROOF_NO_SANDBOX') === '1' || process.getuid?.() === 0;
if (!EMAIL || !PASSWORD) {
  console.error('[login-token] PROOF_LOGIN_EMAIL and PROOF_LOGIN_PASSWORD are required');
  process.exit(2);
}

const PROOF_ROOT = path.dirname(fileURLToPath(import.meta.url));
const require = createRequire(path.join(PROOF_ROOT, '..', 'web', 'package.json'));
const { chromium } = require('playwright');

const browser = await chromium.launch({
  headless: true,
  args: [
    ...(NO_SANDBOX ? ['--no-sandbox'] : []),
    // See run.mjs: a broken local DNS path can be bypassed for the run with PROOF_HOST_RESOLVER.
    ...(env('PROOF_HOST_RESOLVER') ? [`--host-resolver-rules=${env('PROOF_HOST_RESOLVER')}`] : []),
  ],
});
let token = '';
try {
  const page = await browser.newPage();
  // keycloak-js exchanges the code during the app's boot: the token endpoint's
  // response IS the bearer, whatever storage the app later keeps it in.
  page.on('response', async (response) => {
    try {
      if (token) return;
      if (response.request().method() !== 'POST') return;
      if (!new URL(response.url()).pathname.endsWith('/protocol/openid-connect/token')) return;
      const body = await response.json();
      if (typeof body?.access_token === 'string' && body.access_token) token = body.access_token;
    } catch {
      /* a non-JSON token answer is not the sign-in's */
    }
  });

  await page.goto(AGENT_URL, { waitUntil: 'domcontentloaded', timeout: 120_000 });
  await page.waitForURL(/\/realms\/[^/]+\/protocol\/openid-connect\/auth/, { timeout: 90_000 });

  const username = page.getByLabel(/username or email/i).or(page.locator('input[name="username"]')).first();
  const password = page.getByLabel(/^password$/i).or(page.locator('input[name="password"]')).first();
  await username.fill(EMAIL);
  await password.fill(PASSWORD);
  await page.getByRole('button', { name: /sign in|log in/i }).or(page.locator('#kc-login')).first().click();

  await page.waitForURL((url) => !String(url).includes('/protocol/openid-connect/auth'), { timeout: 120_000 });
  // The token exchange races the redirect home; give its response a moment.
  for (let attempt = 0; attempt < 120 && !token; attempt += 1) await page.waitForTimeout(500);
} finally {
  await browser.close();
}

if (!token) {
  console.error('[login-token] no access token was captured: check the credentials and the realm');
  process.exit(1);
}
// A trailing newline matters: the lease wrapper prints its "released" line after this stdout,
// and without the break it merges into the signature (base64 corruption). run.mjs reads the token
// by whole lines, so the newline is the contract.
process.stdout.write(`${token}\n`);

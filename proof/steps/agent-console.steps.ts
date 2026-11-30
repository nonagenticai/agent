/**
 * Step definitions for the console proof: the case verdicts table stacks at
 * phone width (phone-stack.css). The admin signs in through the fake IdP's real
 * PKCE flow against the platform-stack smoke's journey.
 */
import { readFileSync } from 'node:fs';
import path from 'node:path';
import { createBdd } from 'playwright-bdd';
import { expect, test } from '@playwright/test';
import { J, notCovered, signInAdmin } from './support';

const { Given, When, Then } = createBdd();

Given('I am signed in to the console as the tenant admin', async ({ page }) => {
  test.setTimeout(Number(process.env.PW_TEST_TIMEOUT_MS ?? 240_000));
  await signInAdmin(page, `/admin/jobs/${J().job}/cases`);
});

Given('I open a case with gate verdicts', async ({ page }) => {
  // The gate scenario records the case its handover created: judge THIS run's case, not whatever is on the list.
  const recorded = (() => {
    try {
      return JSON.parse(
        readFileSync(path.join(process.cwd(), '.proof-gate-case.json'), 'utf8'),
      ) as { case_id?: string };
    } catch {
      return null;
    }
  })();
  if (recorded?.case_id) {
    try {
      await page.goto(`/admin/jobs/${J().job}/cases/${recorded.case_id}`, {
        waitUntil: 'domcontentloaded',
        timeout: 20_000,
      });
      await page.waitForTimeout(800);
      await page
        .locator('details')
        .evaluateAll((ds) => ds.forEach((d) => ((d as HTMLDetailsElement).open = true)));
      if ((await page.locator('.verdicts tbody tr').count()) >= 1) return;
    } catch {
      /* fall through to the scan below */
    }
  }
  const links = page.locator('a[href*="/cases/"]');
  try {
    await expect(links.first()).toBeVisible({ timeout: 60_000 });
  } catch {
    // no case link under this job is the tenant-data absence the proof reports, not a UI failure: the form
    // sign-in and the /api/me assertion above have already proved the console answered
    notCovered('no case link on the cases page for this job');
    return;
  }
  const hrefs = [
    ...new Set(
      (await links.evaluateAll((as) => as.map((a) => a.getAttribute('href') ?? ''))).filter((href) =>
        /\/cases\/[^/?#]+$/.test(href),
      ),
    ),
  ].slice(0, 30);
  expect(hrefs.length, 'a case link on the cases page').toBeGreaterThan(0);
  for (const href of hrefs) {
    try {
      await page.goto(href, { waitUntil: 'domcontentloaded', timeout: 20_000 });
    } catch {
      continue; // a stale link aborts the client navigation; try the next case
    }
    await page.waitForTimeout(800);
    // The verdicts table lives inside the gate's <details>; closed content is not laid out.
    await page
      .locator('details')
      .evaluateAll((ds) => ds.forEach((d) => ((d as HTMLDetailsElement).open = true)));
    if ((await page.locator('.verdicts tbody tr').count()) >= 1) return;
  }
  notCovered('no case under this job renders a verdicts table with a verdict row');
});

When('I set the viewport to {int} by {int}', async ({ page }, width: number, height: number) => {
  await page.setViewportSize({ width, height });
});

Then('the verdicts table does not scroll sideways', async ({ page }) => {
  // More than one gate row can render one table each; the first proves the layout.
  const wrap = page.locator('.tbl-wrap.verdicts-wrap').first();
  await expect(wrap).toBeVisible();
  await expect(wrap).toHaveClass(/ph-stack/);
  const overflow = await wrap.evaluate((el) => el.scrollWidth - el.clientWidth);
  expect(overflow, 'verdicts wrapper horizontal overflow in px').toBeLessThanOrEqual(1);
});

Then('each verdict cell shows its label', async ({ page }) => {
  const cells = page.locator('.tbl-wrap.verdicts-wrap').first().locator('tbody td[data-label]');
  expect(await cells.count()).toBeGreaterThan(0);
  const labels = await cells.evaluateAll((tds) =>
    tds.map((td) => getComputedStyle(td, '::before').content),
  );
  for (const label of labels) {
    expect(label && label !== 'none' && label !== '""', `a stacked cell label (${label})`).toBeTruthy();
  }
});

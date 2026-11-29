/**
 * Step definitions for the console proof: the case verdicts table stacks at
 * phone width (phone-stack.css). The admin signs in through the fake IdP's real
 * PKCE flow against the platform-stack smoke's journey.
 */
import { createBdd } from 'playwright-bdd';
import { expect } from '@playwright/test';
import { J, signInAdmin } from './support';

const { Given, When, Then } = createBdd();

Given('I am signed in to the console as the tenant admin', async ({ page }) => {
  await signInAdmin(page, `/admin/jobs/${J().job}/cases`);
});

Given('I open a case with gate verdicts', async ({ page }) => {
  const links = page.locator('a[href*="/cases/"]');
  await expect(links.first()).toBeVisible({ timeout: 60_000 });
  const hrefs = (await links.evaluateAll((as) => as.map((a) => a.getAttribute('href') ?? '')))
    .filter((href) => /\/cases\/[^/?#]+$/.test(href))
    .slice(0, 12);
  expect(hrefs.length, 'a case link on the cases page').toBeGreaterThan(0);
  for (const href of hrefs) {
    await page.goto(href);
    // The verdicts table lives inside the gate's <details>; closed content is not laid out.
    await page
      .locator('details')
      .evaluateAll((ds) => ds.forEach((d) => ((d as HTMLDetailsElement).open = true)));
    if ((await page.locator('.verdicts tbody tr').count()) >= 2) return;
  }
  throw new Error('no case under this job renders a verdicts table with two rows');
});

When('I set the viewport to {int} by {int}', async ({ page }, width: number, height: number) => {
  await page.setViewportSize({ width, height });
});

Then('the verdicts table does not scroll sideways', async ({ page }) => {
  const wrap = page.locator('.tbl-wrap.verdicts-wrap');
  await expect(wrap).toBeVisible();
  await expect(wrap).toHaveClass(/ph-stack/);
  const overflow = await wrap.evaluate((el) => el.scrollWidth - el.clientWidth);
  expect(overflow, 'verdicts wrapper horizontal overflow in px').toBeLessThanOrEqual(1);
});

Then('each verdict cell shows its label', async ({ page }) => {
  const cells = page.locator('.verdicts tbody td[data-label]');
  expect(await cells.count()).toBeGreaterThan(0);
  const labels = await cells.evaluateAll((tds) =>
    tds.map((td) => getComputedStyle(td, '::before').content),
  );
  for (const label of labels) {
    expect(label && label !== 'none' && label !== '""', `a stacked cell label (${label})`).toBeTruthy();
  }
});

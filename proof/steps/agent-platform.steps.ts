/**
 * Step definitions for the platform proof: the F-37 credential-key card on /platform/licensing and the F-05
 * onboarding readiness card on the workspace home. Both are READ-ONLY console checks against the deployed app.
 * Neither scenario is data-gated: a missing card fails the run, it never records `not_covered`.
 */
import { createBdd } from 'playwright-bdd';
import { expect, test } from '@playwright/test';
import { signInAdmin } from './support';

const { Given, When, Then } = createBdd();

Given('I am signed in to the console as a platform super admin', async ({ page }) => {
	test.setTimeout(Number(process.env.PW_TEST_TIMEOUT_MS ?? 240_000));
	// /platform/* is super_admin only. On the fake IdP the `sa` persona carries that client role; on Keycloak
	// the proof's own admin must hold it, and the Then step names the failure when it does not.
	await signInAdmin(page, '/platform/licensing', 'sa');
});

When('I open the platform licensing page', async ({ page }) => {
	await expect(page).toHaveURL((url) => url.pathname === '/platform/licensing', { timeout: 30_000 });
});

Then('the credential keys card names a current key per configured keyring', async ({ page }) => {
	// The card lives inside LoadState: rows appear only once GET /api/platform/licensing has answered.
	const rows = page.getByTestId('credential-key');
	const deadline = Date.now() + 60_000;
	while ((await rows.count()) === 0) {
		if (await page.getByTestId('super-admin-only').count()) {
			throw new Error(
				'/platform/licensing showed the super-admin-only notice: F-37 needs the proof admin to hold the platform super_admin role',
			);
		}
		if (Date.now() >= deadline) {
			throw new Error('no [data-testid="credential-key"] row rendered on /platform/licensing within 60 s');
		}
		await page.waitForTimeout(500);
	}
	await expect(page.getByText('Credential keys — at-rest rotation')).toBeVisible();
	const texts = await rows.allInnerTexts();
	expect(texts.length, 'a credential-key row').toBeGreaterThanOrEqual(1);
	for (const text of texts) {
		// One row per keyring: a configured ring names the kid that seals new values, an absent one says so.
		expect(text, `row names its current kid or "not configured": ${text}`).toMatch(
			/current \S+|not configured/,
		);
	}
});

Given('I am signed in to the console as a workspace member', async ({ page }) => {
	test.setTimeout(Number(process.env.PW_TEST_TIMEOUT_MS ?? 240_000));
	// The workspace home signs in as a member with a tenant role, not through the super_admin platform view.
	await signInAdmin(page, '/admin');
});

When('I open the workspace home', async ({ page }) => {
	await expect(page).toHaveURL((url) => url.pathname === '/admin', { timeout: 30_000 });
});

Then('the onboarding card shows its data readiness', async ({ page }) => {
	const card = page.getByTestId('onboarding-card');
	await expect(card).toBeVisible({ timeout: 60_000 });
	// The card always carries the data-readiness chip; the stored answers only choose which wording. A missing
	// chip is exactly the regression this scenario exists to catch.
	await expect(card).toContainText(/Data readiness (looks good|needs attention)/);
});

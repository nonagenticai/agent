// Tenant services contract v1: /admin/services replaces the old provider-slot UI. The page shows the four groups in
// catalogue order (LLM tiers, Decision model, Models, Data plane with strata_rag / strata_ingest last) and every row
// has a write-only token input. Runs on the real local platform stack (scripts/local/web-e2e.sh).
import { expect, test, type Page } from '@playwright/test';
import { signIn as signInAs } from './stack';

function watchConsole(page: Page): string[] {
	const errors: string[] = [];
	page.on('console', (m) => {
		if (m.type() === 'error') errors.push(m.text());
	});
	page.on('pageerror', (e) => errors.push(String(e)));
	return errors;
}

test('customer tenant: services page shows four groups in catalogue order and a write-only token input', async ({
	page,
}) => {
	const errors = watchConsole(page);
	await signInAs(page, 'admin', '/admin/services');
	await expect(page.getByTestId('services-page')).toBeVisible({ timeout: 20_000 });
	const groups = page.locator('[data-testid="services-page"] [data-group]');
	expect(await groups.evaluateAll((els) => els.map((e) => (e as HTMLElement).dataset.group))).toEqual([
		'llm',
		'decision',
		'models',
		'data',
	]);
	await expect(page.getByTestId('service-group-llm')).toContainText('Small LLM');
	await expect(page.getByTestId('service-group-llm')).toContainText('Medium LLM');
	await expect(page.getByTestId('service-group-llm')).toContainText('Large LLM');
	await expect(page.getByTestId('service-group-decision')).toContainText('Decision model');
	await expect(page.getByTestId('service-group-data')).toContainText('Strata RAG');
	await expect(page.getByTestId('service-group-data')).toContainText('Strata ingest');

	const token = page.getByTestId('service-row-llm_medium').getByLabel('Token');
	await expect(token).toHaveAttribute('type', 'password');
	await expect(token).toHaveValue('');
	expect(errors).toEqual([]);
});

test('customer tenant: strata rows show an optional override and model services show no platform fallback copy', async ({
	page,
}) => {
	const errors = watchConsole(page);
	await signInAs(page, 'admin', '/admin/services');
	await expect(page.getByTestId('service-row-strata_rag')).toBeVisible({ timeout: 20_000 });
	await expect(page.getByTestId('service-row-strata_rag')).toContainText(/optional override/i);
	await expect(page.getByTestId('service-row-strata_ingest')).toContainText(/optional override/i);
	const models = page.getByTestId('service-group-models');
	await expect(models).not.toContainText(/platform default/i);
	await expect(models).not.toContainText(/fallback/i);
	expect(errors).toEqual([]);
});

// Job Authoring Assistant (docs/plans/job-authoring-assistant/DESIGN.md) local acceptance on the REAL
// platform stack (scripts/local/web-e2e.sh): the tenant admin signs in, opens /admin/assistant, creates a
// session, attaches a document, sends a natural request, sees the classification candidate card and the
// blocking question, picks the candidate to draft the job proposal, waives the question, accepts the
// proposal (the job is created through the ordinary handler) and runs the read-only portfolio analysis.
// Nothing in the browser is mocked; the model is the fake LLM's deterministic authoring script
// (scripts/local/kc-fake-llm.mjs). No ids are typed by the admin (owner KYC ruling 2026-10-26).
import { dirname, join } from 'node:path';
import { fileURLToPath } from 'node:url';
import { expect, test } from '@playwright/test';
import { Api, J, KCADMIN, ok, signIn, viaUi, watchConsole } from './stack';

const FIX = join(dirname(fileURLToPath(import.meta.url)), 'fixtures', 'authoring');

/**
 * An inference-router bundle token for the journey tenant: the stack's fake LLM refuses any other bearer
 * (scripts/local/kc-fake-llm.mjs), exactly like the real router behind a BYO provider's key.
 */
async function inferenceToken(): Promise<string> {
	const r = await fetch(
		`${KCADMIN()}/internal/tenants/${J().tenant}/bundle-token?app=inference-router&bundle=agent&ttl_minutes=30`,
		{ method: 'POST', headers: { authorization: 'Bearer ja-e2e-harness' } },
	);
	expect(r.status, 'mint inference-router bundle token').toBe(201);
	const body = (await r.json()) as { token?: string };
	expect(body.token, 'bundle token').toBeTruthy();
	return body.token!;
}

/** The tenant's generator use bound to the fake LLM (authoring resolves the tenant `generator` provider). Idempotent. */
async function ensureGenerator(): Promise<void> {
	const admin = await Api.as('admin');
	const uses = ok(await admin.get('/api/providers'), 'GET /api/providers');
	const secret = await inferenceToken();
	const bound = (uses.uses ?? []).find((u: any) => (u.use ?? u.use_name) === 'generator' && u.provider_id);
	const providers: any[] = uses.providers ?? [];
	const mine = bound ? providers.find((p) => p.id === bound.provider_id) : null;
	if (mine && String(mine.name).startsWith('ja-e2e-generator')) {
		// a fresh bundle token each run (the minted token expires); the stack's fake LLM refuses any other bearer
		ok(
			await admin.put(`/api/providers/${mine.id}`, {
				name: mine.name,
				kind: 'openai',
				base_url: process.env.PS_E2E_LLM,
				models: ['local-llm'],
				secret,
			}),
			'refresh the tenant generator provider secret',
		);
	} else {
		const made = ok(
			await admin.post('/api/providers', {
				name: `ja-e2e-generator-${Date.now()}`,
				kind: 'openai',
				base_url: process.env.PS_E2E_LLM,
				models: ['local-llm'],
				secret,
			}),
			'create the tenant generator provider',
		);
		ok(
			await admin.put('/api/providers/uses/generator', {
				provider_id: made.id,
				model: 'local-llm',
			}),
			'bind the generator use',
		);
	}
	await admin.dispose();
}

test.describe('job authoring assistant', () => {
	test.skip(({ isMobile }) => isMobile, 'desktop layout; the phone layout is covered by the web unit suite');

	test('tenant admin creates a job through the assistant: upload, question, proposal, accept, portfolio', async ({
		page,
	}) => {
		await ensureGenerator();
		const errors = watchConsole(page);
		await signIn(page, 'admin', '/admin/assistant');
		await expect(page.getByRole('heading', { name: 'Job authoring assistant' })).toBeVisible();
		await expect(page.getByTestId('authoring-sessions')).toBeVisible();

		// ---- create a session
		const title = `Home goods assistant ${Date.now()}`;
		await page.getByLabel('Title', { exact: true }).fill(title);
		const created = ok(
			await viaUi(page, 'POST', /^\/api\/authoring\/sessions$/, () =>
				page.getByRole('button', { name: 'New session', exact: true }).click(),
			),
			'create session',
		);
		const sessionId = created.id as string;
		expect(sessionId, 'session id').toBeTruthy();
		await expect(page.getByTestId('authoring-sessions')).toContainText(title);

		// ---- attach the tenant's own document (inline ingest into the session leaf store)
		const uploaded = ok(
			await viaUi(page, 'POST', new RegExp(`^/api/authoring/sessions/${sessionId}/attachments$`), () =>
				page.getByLabel('Choose files to upload').setInputFiles(join(FIX, 'shop.txt')),
			),
			'upload attachment',
		);
		expect(uploaded.artifacts?.[0]?.file_name, 'artifact name').toBe('shop.txt');
		expect(['ingesting', 'stored'], 'artifact state').toContain(uploaded.artifacts?.[0]?.state);
		await expect(page.getByTestId('authoring-artifacts')).toContainText('shop.txt');

		// ---- send the admin's natural request: classify -> blocking question
		await page
			.getByLabel('Message', { exact: true })
			.fill(
				'We run an online shop for home goods. I want a customer support agent that answers delivery, returns and refund questions. Please review our attached description.',
			);
		const first = ok(
			await viaUi(page, 'POST', new RegExp(`^/api/authoring/sessions/${sessionId}/messages$`), () =>
				page.getByRole('button', { name: 'Send', exact: true }).click(),
			),
			'send first message',
		);
		const assistantTurn = first.turn;
		expect(assistantTurn?.role, 'assistant turn').toBe('assistant');
		const tools = (assistantTurn?.tool_calls ?? []).map((t: any) => t.tool);
		expect(tools, 'tools used in the first turn').toEqual(
			expect.arrayContaining(['classify_industry', 'ask_question']),
		);
		const classifyRecord = (assistantTurn?.tool_calls ?? []).find(
			(t: any) => t.tool === 'classify_industry' && t.status === 'ok',
		);
		expect(classifyRecord, 'classification ran').toBeTruthy();
		expect(
			(assistantTurn?.candidates ?? []).length,
			'classification candidates persisted on the assistant turn',
		).toBeGreaterThan(0);
		const qId = first.session?.questions?.[0]?.id as string;
		expect(qId, 'blocking question recorded').toBeTruthy();
		expect(first.session?.complete, 'session not complete while a blocking question is open').toBe(false);
		expect(first.session?.open_question_ids ?? [], 'open blocking question listed').toContain(qId);

		await expect(page.getByTestId('authoring-transcript')).toContainText('classified the request');
		await expect(page.getByTestId('authoring-questions')).toContainText(
			'Should customer support be the primary department for this job?',
		);
		await expect(page.getByText('Not complete: 1 blocking question still open.')).toBeVisible();

		// ---- the classification candidate card renders and its pick drafts the job proposal
		const candidates = page.getByTestId('authoring-candidates');
		await expect(candidates).toBeVisible();
		await expect(candidates).toContainText('retail / customer_service');
		await expect(candidates).toContainText('industry_dept/retail/customer_service');
		const drafted = ok(
			await viaUi(page, 'POST', new RegExp(`^/api/authoring/sessions/${sessionId}/proposals$`), () =>
				candidates
					.getByRole('button', { name: /^Use candidate / })
					.first()
					.click(),
			),
			'draft proposal from candidate',
		);
		const proposal = drafted.proposal;
		expect(proposal, 'create_job proposal drafted').toBeTruthy();
		expect(proposal.kind, 'proposal kind').toBe('create_job');
		expect(proposal.state, 'proposal open').toBe('open');
		await expect(page.getByTestId('authoring-proposals')).toContainText('Create job');

		// ---- waive the blocking question in the UI
		const waived = ok(
			await viaUi(
				page,
				'POST',
				new RegExp(`^/api/authoring/sessions/${sessionId}/questions/${qId}/answer$`),
				() => page.getByTestId('authoring-questions').getByRole('button', { name: 'Waive' }).click(),
			),
			'waive question',
		);
		expect(waived.question?.state, 'question waived').toBe('waived');
		await expect(page.getByTestId('authoring-questions')).toContainText('waived');
		await expect(page.getByText('Not complete: 1 blocking question still open.')).toHaveCount(0);

		// ---- accept the proposal in the UI: the job is created through the ordinary handler
		const accepted = ok(
			await viaUi(page, 'POST', new RegExp(`^/api/authoring/proposals/${proposal.id}/accept$`), () =>
				page.getByTestId('authoring-proposals').getByRole('button', { name: 'Accept' }).click(),
			),
			'accept proposal',
		);
		expect(accepted.proposal?.state, 'proposal accepted').toBe('accepted');
		expect(accepted.job?.key, 'job summary key returned').toBeTruthy();
		expect(accepted.job?.label, 'job summary label returned').toBeTruthy();
		expect(accepted.draft_ledger_id, 'ledger row written').toBeTruthy();
		await expect(page.getByTestId('authoring-proposals')).toContainText('accepted');

		const admin = await Api.as('admin');
		const jobs = ok(await admin.get('/api/jobs'), 'GET /api/jobs');
		const list: any[] = jobs.items ?? jobs.jobs ?? jobs;
		const newKey = accepted.job?.key as string;
		expect(newKey, 'accepted job key').toBeTruthy();
		expect(
			list.some((j: any) => j.key === newKey),
			`the accepted job ${newKey} is in the tenant jobs list`,
		).toBe(true);
		await admin.dispose();

		// ---- read-only portfolio analysis
		const analysis = ok(
			await viaUi(page, 'POST', /^\/api\/authoring\/portfolio\/analyse$/, () =>
				page.getByRole('button', { name: 'Analyse portfolio', exact: true }).click(),
			),
			'analyse portfolio',
		);
		expect(Array.isArray(analysis.recommendations), 'recommendations list').toBe(true);
		const kinds = (analysis.recommendations as any[]).map((r) => r.kind);
		// The smoke job and the accepted job overlap on department/activities: both signals are deterministic.
		expect(kinds, 'recommendation kinds').toEqual(
			expect.arrayContaining(['combine', 'low_volume_duplicate']),
		);
		const combine = (analysis.recommendations as any[]).find((r) => r.kind === 'combine');
		expect(combine?.job_ids?.length, 'combine names both jobs').toBeGreaterThanOrEqual(2);
		expect(combine?.evidence, 'combine carries evidence').toBeTruthy();
		await expect(page.getByTestId('authoring-recommendations')).toBeVisible();
		await expect(page.getByTestId('authoring-recommendations')).toContainText('Combine');
		await expect(page.getByTestId('authoring-recommendations')).toContainText('Low-volume duplicate');

		expect(errors, 'browser console errors').toEqual([]);
		expect(J().tenant, 'journey tenant still present').toBeTruthy();
	});
});

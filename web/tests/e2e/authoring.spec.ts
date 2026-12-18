// Job Authoring Assistant (docs/plans/job-authoring-assistant/DESIGN.md) local acceptance on the REAL
// platform stack (scripts/local/web-e2e.sh): the tenant admin signs in, opens /admin/assistant, creates a
// session, attaches a document, sends a natural request, sees the classification candidate card and the
// blocking question, picks the candidate to draft the job proposal, waives the question, accepts the
// proposal (the job is created through the ordinary handler) and runs the read-only portfolio analysis.
// Nothing in the browser is mocked; the model is the fake LLM's deterministic authoring script
// (scripts/local/kc-fake-llm.mjs). No customer lookup ids, emails or order numbers are typed (owner KYC ruling
// 2026-10-26); the review message names the job by the admin's own job key — a config slug the admin just created.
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

	test('tenant admin creates a job through the assistant: upload, question, proposal, accept, portfolio, chat answer, journey draft', async ({
		page,
	}) => {
		await ensureGenerator();
		const admin = await Api.as('admin');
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
		// The upload route records the artifact `ingesting` before it returns; the job settles on a session read.
		expect(uploaded.artifacts?.[0]?.state, 'artifact state after upload').toBe('ingesting');
		await expect(page.getByTestId('authoring-artifacts')).toContainText('shop.txt');
		await expect(page.getByTestId('authoring-artifacts')).toContainText(/ingesting|stored/);
		const sessionArtifact = async (): Promise<any> => {
			const view = ok(await admin.get(`/api/authoring/sessions/${sessionId}`), 'GET session view');
			return (view.artifacts ?? []).find((a: any) => a.file_name === 'shop.txt');
		};
		await expect.poll(async () => (await sessionArtifact())?.state, { timeout: 15_000 }).toBe('stored');
		const uploadedArtifact = await sessionArtifact();
		expect(uploadedArtifact?.file_name, 'uploaded artifact present').toBe('shop.txt');
		expect(uploadedArtifact?.document_ids?.length, 'stored artifact document ids').toBe(1);
		expect(uploadedArtifact?.passages?.length, 'stored artifact passages').toBeGreaterThan(0);
		expect(
			uploadedArtifact?.passages?.[0]?.text,
			'first passage carries the uploaded shop.txt text',
		).toContain('Home & Hearth is an online shop selling home goods and gifts to customers across Europe.');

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
		const candidate = assistantTurn?.candidates?.[0];
		expect(candidate?.evidence?.length, 'classification candidate carries evidence').toBeGreaterThan(0);
		const storedArtifact = (first.session?.artifacts ?? []).find((a: any) => a.file_name === 'shop.txt');
		expect(storedArtifact?.state, 'artifact stored before classification').toBe('stored');
		expect(storedArtifact?.document_ids?.length, 'stored artifact document ids').toBe(1);
		expect(storedArtifact?.passages?.length, 'stored artifact passages').toBeGreaterThan(0);
		const passageEvidence = (candidate?.evidence ?? []).find(
			(e: any) => e.kind === 'passage' && e.source === 'shop.txt',
		);
		expect(passageEvidence, 'candidate evidence quotes the uploaded shop.txt passage').toBeTruthy();
		expect(passageEvidence?.quote, 'candidate evidence quote is a real shop.txt line').toContain(
			'Home & Hearth is an online shop selling home goods and gifts to customers across Europe.',
		);
		const qId = first.session?.questions?.[0]?.id as string;
		expect(qId, 'blocking question recorded').toBeTruthy();
		expect(first.session?.complete, 'session not complete while a blocking question is open').toBe(false);
		expect(first.session?.open_question_ids ?? [], 'open blocking question listed').toContain(qId);

		await expect(page.getByTestId('authoring-transcript')).toContainText('classified the request');
		await expect(page.getByTestId('authoring-transcript')).toContainText('Attached: shop.txt');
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
		// M3: the picked candidate is marked and disabled while its proposal is open.
		const pickedButton = candidates
			.locator('li.cand')
			.first()
			.getByRole('button', { name: /^Picked candidate / });
		await expect(pickedButton).toBeDisabled();
		await expect(pickedButton).toHaveText('Picked');
		// M7: Accept stays disabled while a blocking question is open.
		const acceptButton = page.getByTestId('authoring-proposals').getByRole('button', { name: /^Accept / });
		await expect(acceptButton).toBeDisabled();
		await expect(acceptButton).toHaveAttribute('title', /Answer or waive the open blocking questions/);

		// ---- waive the blocking question in the UI
		const waived = ok(
			await viaUi(
				page,
				'POST',
				new RegExp(`^/api/authoring/sessions/${sessionId}/questions/${qId}/answer$`),
				() =>
					page
						.getByTestId('authoring-questions')
						.getByRole('button', { name: /^Waive / })
						.click(),
			),
			'waive question',
		);
		expect(waived.question?.state, 'question waived').toBe('waived');
		await expect(page.getByTestId('authoring-questions')).toContainText('waived');
		await expect(page.getByText('Not complete: 1 blocking question still open.')).toHaveCount(0);
		await expect(acceptButton).toBeEnabled();

		// ---- accept the proposal in the UI: the job is created through the ordinary handler
		const accepted = ok(
			await viaUi(page, 'POST', new RegExp(`^/api/authoring/proposals/${proposal.id}/accept$`), () =>
				page
					.getByTestId('authoring-proposals')
					.getByRole('button', { name: /^Accept / })
					.click(),
			),
			'accept proposal',
		);
		expect(accepted.proposal?.state, 'proposal accepted').toBe('accepted');
		expect(accepted.job?.key, 'job summary key returned').toBeTruthy();
		expect(accepted.job?.label, 'job summary label returned').toBeTruthy();
		expect(accepted.draft_ledger_id, 'ledger row written').toBeTruthy();
		await expect(page.getByTestId('authoring-proposals')).toContainText('accepted');

		const jobs = ok(await admin.get('/api/jobs'), 'GET /api/jobs');
		const list: any[] = jobs.items ?? jobs.jobs ?? jobs;
		const newKey = accepted.job?.key as string;
		expect(newKey, 'accepted job key').toBeTruthy();
		expect(
			list.some((j: any) => j.key === newKey),
			`the accepted job ${newKey} is in the tenant jobs list`,
		).toBe(true);
		// M2: the created job is shown by key + label with a link to its page (not just a uuid).
		const createdJob = page.getByTestId('created-job');
		await expect(createdJob).toContainText(newKey);
		await expect(createdJob).toContainText(accepted.job.label as string);
		await expect(createdJob.getByRole('link')).toHaveAttribute(
			'href',
			`/admin/jobs/${encodeURIComponent(newKey)}`,
		);

		// ---- read-only portfolio analysis
		const analysis = ok(
			await viaUi(page, 'POST', /^\/api\/authoring\/portfolio\/analyse$/, () =>
				page.getByRole('button', { name: 'Analyse portfolio', exact: true }).click(),
			),
			'analyse portfolio',
		);
		const recommendations = analysis.recommendations as any[];
		expect(Array.isArray(recommendations), 'recommendations list').toBe(true);
		const kinds = recommendations.map((r) => r.kind);
		// The smoke job and the accepted job overlap on department/activities: both signals are deterministic.
		expect(kinds, 'recommendation kinds').toEqual(
			expect.arrayContaining(['combine', 'low_volume_duplicate']),
		);
		const combine = recommendations.find((r) => r.kind === 'combine');
		expect(combine?.job_ids?.length, 'combine names both jobs').toBeGreaterThanOrEqual(2);
		// M7: evidence.jobs carries distinct job ids and keys.
		const combineJobs = Array.isArray(combine?.evidence?.jobs) ? combine.evidence.jobs : [];
		expect(combineJobs.length, 'combine evidence names at least two jobs').toBeGreaterThanOrEqual(2);
		expect(
			combineJobs.every((j: any) => typeof j?.id === 'string' && j.id && typeof j?.key === 'string' && j.key),
			'combine evidence jobs carry id + key',
		).toBe(true);
		expect(
			new Set(combineJobs.map((j: any) => j.id)).size,
			'distinct combine job ids',
		).toBeGreaterThanOrEqual(2);
		expect(combine.job_ids, 'combine job_ids agree with evidence jobs').toEqual(
			expect.arrayContaining(combineJobs.map((j: any) => j.id)),
		);
		await expect(page.getByTestId('authoring-recommendations')).toBeVisible();
		await expect(page.getByTestId('authoring-recommendations')).toContainText('Combine');
		await expect(page.getByTestId('authoring-recommendations')).toContainText('Low-volume duplicate');
		await expect(page.getByTestId('authoring-recommendations')).toContainText(newKey);

		// ---- E1: a chat reply answers the open blocking question (instead of the Questions card)
		const chatTitle = `Chat answer ${Date.now()}`;
		await page.getByLabel('Title', { exact: true }).fill(chatTitle);
		await page.getByRole('combobox', { name: 'Scope' }).click();
		await page.getByRole('option', { name: 'Create a new job' }).click();
		const e1Session = ok(
			await viaUi(page, 'POST', /^\/api\/authoring\/sessions$/, () =>
				page.getByRole('button', { name: 'New session', exact: true }).click(),
			),
			'create E1 session',
		);
		const e1Id = e1Session.id as string;
		expect(e1Session.scope, 'E1 session scope').toBe('create');
		await expect(page.getByTestId('authoring-sessions')).toContainText(chatTitle);
		await page
			.getByLabel('Message', { exact: true })
			.fill(
				'We run an online shop for home goods. I want a customer support agent that answers delivery, returns and refund questions.',
			);
		const e1First = ok(
			await viaUi(page, 'POST', new RegExp(`^/api/authoring/sessions/${e1Id}/messages$`), () =>
				page.getByRole('button', { name: 'Send', exact: true }).click(),
			),
			'E1 first message',
		);
		const e1Question = e1First.session?.questions?.[0];
		expect(e1Question?.state, 'E1 blocking question asked').toBe('asked');
		const e1Pick = ok(
			await viaUi(page, 'POST', new RegExp(`^/api/authoring/sessions/${e1Id}/proposals$`), () =>
				page
					.getByTestId('authoring-candidates')
					.getByRole('button', { name: /^Use candidate / })
					.first()
					.click(),
			),
			'E1 pick candidate',
		);
		expect(e1Pick.proposal?.kind, 'E1 create_job proposal open').toBe('create_job');
		await page.getByLabel('Message', { exact: true }).fill('The answer is customer service.');
		const e1Answered = ok(
			await viaUi(page, 'POST', new RegExp(`^/api/authoring/sessions/${e1Id}/messages$`), () =>
				page.getByRole('button', { name: 'Send', exact: true }).click(),
			),
			'E1 chat answer',
		);
		const answeredQuestion = (e1Answered.session?.questions ?? []).find((q: any) => q.id === e1Question.id);
		expect(answeredQuestion?.state, 'E1 question answered from chat').toBe('answered');
		expect(answeredQuestion?.answer, 'E1 answer stored').toContain('customer service');
		expect(e1Answered.session?.complete, 'E1 session complete after chat answer').toBe(true);
		const answerTool = (e1Answered.turn?.tool_calls ?? []).find((t: any) => t.tool === 'answer_question');
		expect(answerTool, 'answer_question tool recorded').toBeTruthy();
		expect(answerTool?.status, 'answer_question succeeded').toBe('ok');
		await expect(page.getByTestId('authoring-questions')).toContainText('answered');
		await expect(page.getByTestId('authoring-state')).toContainText('complete');
		await expect(page.getByTestId('authoring-transcript')).toContainText('recorded your answer');

		// ---- E2: a review session drafts proposals for the created job and starts its journey draft
		const reviewTitle = `Journey review ${Date.now()}`;
		await page.getByLabel('Title', { exact: true }).fill(reviewTitle);
		await page.getByRole('combobox', { name: 'Scope' }).click();
		await page.getByRole('option', { name: 'Review existing jobs' }).click();
		const reviewSession = ok(
			await viaUi(page, 'POST', /^\/api\/authoring\/sessions$/, () =>
				page.getByRole('button', { name: 'New session', exact: true }).click(),
			),
			'create review session',
		);
		expect(reviewSession.scope, 'review session scope').toBe('review');
		const reviewId = reviewSession.id as string;
		await expect(page.getByTestId('authoring-sessions')).toContainText(reviewTitle);
		await expect(page.getByTestId('authoring-state')).toContainText('Review jobs');
		await page
			.getByLabel('Message', { exact: true })
			.fill(`Please review the retail customer service journey for job ${newKey}.`);
		const reviewed = ok(
			await viaUi(page, 'POST', new RegExp(`^/api/authoring/sessions/${reviewId}/messages$`), () =>
				page.getByRole('button', { name: 'Send', exact: true }).click(),
			),
			'send review message',
		);
		const reviewTools = (reviewed.turn?.tool_calls ?? []).map((t: any) => t.tool);
		expect(reviewTools, 'review ran read_job then draft_job_proposal').toEqual(
			expect.arrayContaining(['read_job', 'draft_job_proposal']),
		);
		const draftTool = (reviewed.turn?.tool_calls ?? []).find((t: any) => t.tool === 'draft_job_proposal');
		expect(draftTool?.status, 'draft_job_proposal succeeded').toBe('ok');
		const journeyProposal = (reviewed.session?.proposals ?? []).find((p: any) => p.kind === 'journey_draft');
		expect(journeyProposal, 'journey_draft proposal drafted').toBeTruthy();
		expect(journeyProposal.state, 'journey proposal open').toBe('open');
		expect(journeyProposal.area, 'journey proposal area').toBe('journey');
		expect(journeyProposal.page, 'journey proposal page').toBe('J4');
		expect(journeyProposal.target_kind, 'journey proposal target kind').toBe('activity');
		expect(journeyProposal.payload?.job_key, 'journey proposal names the job').toBe(newKey);
		expect(
			(journeyProposal.payload?.evidence ?? []).some((e: any) => e.kind === 'tenant_profile'),
			'review draft comes from explicit classification, not the tenant profile fallback',
		).toBe(false);
		await expect(page.getByTestId('authoring-proposals')).toContainText('Journey draft');
		const startJourney = page
			.getByTestId('authoring-proposals')
			.getByRole('button', { name: /^Start journey draft/ });
		await expect(startJourney).toBeVisible();
		const acceptedRun = ok(
			await viaUi(page, 'POST', new RegExp(`^/api/authoring/proposals/${journeyProposal.id}/accept$`), () =>
				startJourney.click(),
			),
			'start journey draft',
		);
		expect(acceptedRun.proposal?.state, 'journey proposal accepted').toBe('accepted');
		expect(typeof acceptedRun.run_id, 'accept returns run_id').toBe('number');
		expect(acceptedRun.job_key, 'accept returns job_key').toBe(newKey);
		expect(acceptedRun.run, 'accept returns the run').toBeTruthy();
		expect(acceptedRun.proposal?.result?.run_id, 'proposal.result carries run_id').toBe(acceptedRun.run_id);
		expect(acceptedRun.proposal?.result?.job_key, 'proposal.result carries job_key').toBe(newKey);
		await expect(page.getByTestId('authoring-proposals')).toContainText('accepted');
		const runLink = page.getByTestId('journey-run-link');
		await expect(runLink).toBeVisible();
		await expect(runLink).toHaveAttribute(
			'href',
			`/admin/jobs/${encodeURIComponent(newKey)}/discovery/runs/${acceptedRun.run_id}`,
		);
		await expect(page.getByTestId('journey-run')).toContainText(String(acceptedRun.run_id));
		const runDetail = ok(
			await admin.get(`/api/jobs/${encodeURIComponent(newKey)}/generator/runs/${acceptedRun.run_id}`),
			'GET tenant generator run',
		);
		expect(runDetail.id, 'tenant generator run readable').toBe(acceptedRun.run_id);
		await admin.dispose();

		expect(errors, 'browser console errors').toEqual([]);
	});
});

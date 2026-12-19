// The Job Authoring Assistant web wiring: every httpAuthoring method sends its DESIGN.md §5.5 request (JSON, one
// SSE `turn` event, or multipart `file` parts), and the page's payload helpers read proposals safely.
import { describe, expect, it } from 'vitest';
import { ApiError } from '../../src/lib/api/errors';
import { httpAuthoring } from '../../src/lib/api/http/authoring';
import type { Req } from '../../src/lib/api/http-client';
import type { SseEvent } from '../../src/lib/api/sse';
import {
	ACCEPT_ANY_ROLES,
	PROPOSAL_ACCEPT_ROLE,
	QUEUED_NOTICE,
	acceptRole,
	artifactVariant,
	attachmentNamesOf,
	candidatesOfTurn,
	confidenceText,
	createdJobOf,
	evidencePairs,
	journeyRunOf,
	latestCandidates,
	openCreateJobFor,
	proposalDetail,
	proposalKindLabel,
	proposalTarget,
	proposalVariant,
	questionVariant,
	recommendationJobs,
	recommendationKindLabel,
	scopeLabel,
	selectionOf,
	sourceVariant,
	suggestionsOf,
	toolCallsOf,
	toolStatusVariant,
	valueText,
	waivedIdsOf,
} from '../../src/routes/admin/assistant/authoring-view';

type Call = { verb: string; path: string; opts?: unknown; form?: FormData };

/** A fake `req` whose JSON, form and stream doors all record the call; the stream replays `events`. */
function fakeReq(answer: unknown = {}, events: SseEvent[] = []) {
	const calls: Call[] = [];
	const req = ((verb: string, path: string, opts?: unknown) => {
		calls.push({ verb, path, opts });
		return Promise.resolve(answer);
	}) as unknown as Req;
	const form = ((verb: string, path: string, data: FormData) => {
		calls.push({ verb, path, form: data });
		return Promise.resolve(answer);
	}) as Req['form'];
	const stream: Req['stream'] = async (verb, path, opts) => {
		calls.push({ verb, path, opts: { body: opts.body } });
		for (const e of events) opts.onEvent(e);
	};
	return { req: Object.assign(req, { form, stream }), calls };
}

const turnEvent = (data: unknown): SseEvent => ({
	event: 'turn',
	data: JSON.stringify(data),
	id: '',
});

describe('httpAuthoring', () => {
	it('sends every session, question, proposal and portfolio route on its unversioned path', async () => {
		const files = [new File(['x'], 'notes.pdf'), new File(['y'], 'call.mp3')];
		const json = fakeReq({});
		const b = httpAuthoring(json.req);
		await b.createAuthoringSession();
		await b.getAuthoringSession('s1');
		await b.sendAuthoringMessage('s1', { text: 'hi' });
		await b.answerAuthoringQuestion('s1', 'q1', { answer: 'retail' });
		await b.answerAuthoringQuestion('s1', 'q2', { waive: true });
		expect(json.calls.map((c) => `${c.verb} ${c.path}`)).toEqual([
			'POST /api/authoring/sessions',
			'GET /api/authoring/sessions/s1',
			'POST /api/authoring/sessions/s1/messages',
			'POST /api/authoring/sessions/s1/questions/q1/answer',
			'POST /api/authoring/sessions/s1/questions/q2/answer',
		]);
		expect(json.calls[0]!.opts).toEqual({ body: {} });
		expect(json.calls[2]!.opts).toEqual({
			body: { text: 'hi', attachments: [], stream: false },
		});
		expect(json.calls[3]!.opts).toEqual({ body: { answer: 'retail' } });
		expect(json.calls[4]!.opts).toEqual({ body: { waive: true } });

		const paths = fakeReq({});
		const c = httpAuthoring(paths.req);
		await c.listAuthoringSessions();
		await c.createAuthoringSession({ title: 'Returns desk', scope: 'review' });
		await c.getAuthoringSession('s 1');
		await c.sendAuthoringMessage('s1', { text: 'Sell returns', attachments: ['a1'], stream: false });
		await c.draftAuthoringProposal('s1', { industry: 'retail', department: 'customer_service' });
		await c.uploadAuthoringAttachments('s1', files);
		await c.listAuthoringQuestions('s1');
		await c.acceptAuthoringProposal('p1');
		await c.analyseAuthoringPortfolio();
		expect(paths.calls).toHaveLength(9);
		expect(paths.calls.map((x) => `${x.verb} ${x.path}`)).toEqual([
			'GET /api/authoring/sessions',
			'POST /api/authoring/sessions',
			'GET /api/authoring/sessions/s%201',
			'POST /api/authoring/sessions/s1/messages',
			'POST /api/authoring/sessions/s1/proposals',
			'POST /api/authoring/sessions/s1/attachments',
			'GET /api/authoring/sessions/s1/questions',
			'POST /api/authoring/proposals/p1/accept',
			'POST /api/authoring/portfolio/analyse',
		]);
		expect(paths.calls[1]!.opts).toEqual({ body: { title: 'Returns desk', scope: 'review' } });
		expect(paths.calls[3]!.opts).toEqual({
			body: { text: 'Sell returns', attachments: ['a1'], stream: false },
		});
		expect(paths.calls[4]!.opts).toEqual({
			body: { industry: 'retail', department: 'customer_service' },
		});
		const uploaded = paths.calls[5]!.form!;
		expect(uploaded.getAll('file').map((f) => (f as File).name)).toEqual(['notes.pdf', 'call.mp3']);
	});

	it('sends the optional job key on a review-scope proposal draft and omits absent fields', async () => {
		const req = fakeReq({});
		const b = httpAuthoring(req.req);
		await b.draftAuthoringProposal('s1', { job: 'care' });
		await b.draftAuthoringProposal('s1', { industry: 'retail' });
		expect(req.calls.map((c) => `${c.verb} ${c.path}`)).toEqual([
			'POST /api/authoring/sessions/s1/proposals',
			'POST /api/authoring/sessions/s1/proposals',
		]);
		expect(req.calls[0]!.opts).toEqual({ body: { job: 'care' } });
		expect(req.calls[1]!.opts).toEqual({ body: { industry: 'retail' } });
	});

	it('reads the streamed reply from the one SSE `turn` event and refuses an empty or unreadable stream', async () => {
		const answer = { turn: { id: 't1', text: 'Done' }, session: { complete: true } };
		const ok = fakeReq(answer, [{ event: 'ping', data: '{}', id: '' }, turnEvent(answer)]).req;
		await expect(httpAuthoring(ok).sendAuthoringMessage('s1', { text: 'go', stream: true })).resolves.toEqual(
			answer,
		);

		const other = fakeReq({}, [{ event: 'ping', data: '{}', id: '' }]).req;
		await expect(
			httpAuthoring(other).sendAuthoringMessage('s1', { text: 'go', stream: true }),
		).rejects.toMatchObject({ code: 'stream_incomplete' });

		const bad = fakeReq({}, [{ event: 'turn', data: 'not json', id: '' }]).req;
		const err = await httpAuthoring(bad)
			.sendAuthoringMessage('s1', { text: 'go', stream: true })
			.catch((e: unknown) => e);
		expect(err).toBeInstanceOf(ApiError);
		expect((err as ApiError).status).toBe(502);
		expect((err as ApiError).code).toBe('bad_response');
	});
});

describe('authoring proposal payload helpers', () => {
	it('reads well-formed suggestions and drops malformed items', () => {
		const sug = suggestionsOf({
			suggestions: [
				{
					field: 'industry',
					value: 'retail',
					source: 'tenant_evidence',
					evidence: [{ kind: 'passage', quote: 'we sell shoes', source: 'doc-1' }, null],
					confidence: 0.82,
				},
				{ field: 42 },
				{ value: 'no field' },
				'bad',
			],
		});
		expect(sug).toHaveLength(1);
		expect(sug[0]).toMatchObject({
			field: 'industry',
			value: 'retail',
			source: 'tenant_evidence',
			confidence: 0.82,
		});
		expect(sug[0]!.evidence).toEqual([{ kind: 'passage', quote: 'we sell shoes', source: 'doc-1' }]);
		expect(suggestionsOf(null)).toEqual([]);
		expect(suggestionsOf({ suggestions: 'nope' })).toEqual([]);
	});

	it('reads waived ids, selection and evidence pairs without trusting the payload shape', () => {
		expect(waivedIdsOf({ waived_question_ids: ['q1', 7, 'q2'] })).toEqual(['q1', 'q2']);
		expect(waivedIdsOf(null)).toEqual([]);
		expect(waivedIdsOf({ waived_question_ids: [] }, { waived_question_ids: ['q9'] })).toEqual(['q9']);
		expect(selectionOf({ selection: { industry: 'retail' } })).toEqual({ industry: 'retail' });
		expect(selectionOf({ selection: null })).toBeNull();
		expect(selectionOf({})).toBeNull();
		expect(evidencePairs({ shared_activities: ['a', 'b'], count: 2, nested: { x: 1 } })).toEqual([
			['shared activities', 'a, b'],
			['count', '2'],
			['nested', '{"x":1}'],
		]);
		expect(evidencePairs({ jobs: [{ id: 'j1', key: 'k', label: 'L' }], count: 1 })).toEqual([['count', '1']]);
		expect(evidencePairs(null)).toEqual([]);
	});

	it('reads classification candidates from a turn safely and picks the latest assistant candidates', () => {
		const turn = {
			candidates: [
				{
					industry: 'retail',
					department: 'customer_service',
					layer_keys: ['industry_dept/retail/customer_service', 3],
					axis_values: [{ axis: 'channel', value: 'chat', why: 'mentioned' }, { axis: 4 }],
					evidence: [{ kind: 'passage', quote: 'we sell shoes', source: 'shop.txt' }, null],
					confidence: 0.86,
					prior_match: true,
				},
				{ industry: 'retail' },
				'bad',
			],
		};
		expect(candidatesOfTurn(turn)).toEqual([
			{
				industry: 'retail',
				department: 'customer_service',
				layer_keys: ['industry_dept/retail/customer_service'],
				axis_values: [{ axis: 'channel', value: 'chat', why: 'mentioned' }],
				evidence: [{ kind: 'passage', quote: 'we sell shoes', source: 'shop.txt' }],
				confidence: 0.86,
				prior_match: true,
			},
		]);
		expect(candidatesOfTurn(null)).toEqual([]);
		expect(candidatesOfTurn({ candidates: ['nope'] as never })).toEqual([]);
		const later = {
			ord: 4,
			role: 'assistant',
			candidates: [
				{
					industry: 'retail',
					department: 'returns',
					layer_keys: [],
					axis_values: [],
					evidence: [],
					confidence: 0.4,
					prior_match: false,
				},
			],
		};
		expect(
			latestCandidates([
				{ ord: 1, role: 'assistant', candidates: turn.candidates as never },
				{ ord: 2, role: 'admin', candidates: turn.candidates as never },
				{ ord: 3, role: 'assistant', candidates: [] },
				later,
			]),
		).toEqual(later.candidates);
		// A later successful classification that returned zero candidates supersedes older candidates.
		expect(
			latestCandidates([
				{ ord: 1, role: 'assistant', candidates: turn.candidates as never },
				{
					ord: 2,
					role: 'assistant',
					candidates: [],
					tool_calls: [{ tool: 'classify_industry', status: 'ok' }],
				},
			]),
		).toEqual([]);
		// A failed classification does not hide the older candidates.
		expect(
			latestCandidates([
				{ ord: 1, role: 'assistant', candidates: turn.candidates as never },
				{
					ord: 2,
					role: 'assistant',
					candidates: [],
					tool_calls: [{ tool: 'classify_industry', status: 'error' }],
				},
			]),
		).toEqual(candidatesOfTurn(turn));
		expect(latestCandidates([])).toEqual([]);
		expect(latestCandidates(null)).toEqual([]);
	});

	it('builds proposal target/detail lines and recommendation job chips from the payload safely', () => {
		expect(
			proposalTarget({
				area: 'jobs',
				page: 'J1',
				target_kind: '',
				job_id: null,
				payload: {},
			}),
		).toBe('jobs · J1');
		expect(
			proposalTarget({
				area: '',
				page: '',
				target_kind: 'selection',
				job_id: 'uuid-1',
				payload: {},
			}),
		).toBe('selection · job uuid-1');
		expect(
			proposalTarget({
				area: 'jobs',
				page: 'J14',
				target_kind: 'selection',
				job_id: 'uuid-1',
				payload: { job_key: 'care' },
			}),
		).toBe('jobs · J14 · selection · job care');
		expect(
			proposalDetail({
				kind: 'selection',
				payload: {
					selection: { industry: 'retail', departments: ['industry_dept/retail/customer_service'] },
				},
			}),
		).toBe('Selection: retail · industry_dept/retail/customer_service');
		expect(
			proposalDetail({
				kind: 'create_job',
				payload: {
					selection: { industry: 'retail', departments: ['industry_dept/retail/customer_service'] },
				},
			}),
		).toBe('Selection: retail · industry_dept/retail/customer_service');
		expect(proposalDetail({ kind: 'knowledge_kind', payload: { stage: 'support', kind: 'faq' } })).toBe(
			'Knowledge kind: support · faq',
		);
		expect(
			proposalDetail({
				kind: 'journey_draft',
				payload: { job_key: 'care', job_label: 'Care desk', department: 'support' },
			}),
		).toBe('Journey draft: Care desk');
		expect(proposalDetail({ kind: 'journey_draft', payload: { job_key: 'care' } })).toBe(
			'Journey draft: care',
		);
		expect(proposalDetail({ kind: 'journey_draft', payload: {} })).toBe('Journey draft');
		expect(proposalDetail({ kind: 'create_job', payload: {} })).toBe('');
		expect(
			recommendationJobs({
				job_ids: ['j1', 'j2'],
				evidence: {
					jobs: [
						{ id: 'j1', key: 'care', label: 'Care desk' },
						{ id: 'j2', key: 'returns', label: '' },
					],
				},
			}),
		).toEqual([
			{ id: 'j1', key: 'care', label: 'Care desk' },
			{ id: 'j2', key: 'returns', label: '' },
		]);
		expect(recommendationJobs({ job_ids: ['j1', 'j2'], evidence: {} })).toEqual([
			{ id: 'j1', key: 'j1', label: '' },
			{ id: 'j2', key: 'j2', label: '' },
		]);
		expect(recommendationJobs({ job_ids: [], evidence: { jobs: 'bad' } })).toEqual([]);
	});

	it('labels variants, sources and values for the page', () => {
		expect(scopeLabel('create')).toBe('New job');
		expect(scopeLabel('other')).toBe('other');
		expect(proposalKindLabel('knowledge_kind')).toBe('Knowledge kind');
		expect(recommendationKindLabel('combine')).toBe('Combine');
		expect(questionVariant('asked')).toBe('warn');
		expect(questionVariant('answered')).toBe('ok');
		expect(artifactVariant('stored')).toBe('ok');
		expect(artifactVariant('queued')).toBe('warn');
		expect(artifactVariant('failed')).toBe('err');
		expect(proposalVariant('accepted')).toBe('ok');
		expect(sourceVariant('tenant_evidence')).toBe('cust');
		expect(sourceVariant('platform_default')).toBe('muted');
		expect(valueText('plain')).toBe('plain');
		expect(valueText(['a', 'b'])).toBe('a, b');
		expect(valueText(null)).toBe('null');
		expect(confidenceText(0.825)).toBe('83%');
		expect(confidenceText(Number.NaN)).toBe('0%');
		expect(QUEUED_NOTICE).toContain('recorded as queued');
		expect(QUEUED_NOTICE).toContain('not kept or ingested yet');
		expect(QUEUED_NOTICE).not.toContain('stored now');
	});

	it('maps each proposal kind to its owning accept role', () => {
		expect(PROPOSAL_ACCEPT_ROLE).toEqual({
			create_job: 'tenant_admin',
			selection: 'release_manager',
			knowledge_kind: 'job_designer',
			journey_draft: 'job_designer',
		});
		expect(acceptRole('create_job')).toBe('tenant_admin');
		expect(acceptRole('selection')).toBe('release_manager');
		expect(acceptRole('knowledge_kind')).toBe('job_designer');
		expect(acceptRole('journey_draft')).toBe('job_designer');
		expect(acceptRole('other')).toBeNull();
		expect([...ACCEPT_ANY_ROLES].sort()).toEqual(['job_designer', 'release_manager', 'tenant_admin']);
	});

	it('reads persisted tool calls, attachment names, journey runs and open create-job matches safely', () => {
		expect(
			toolCallsOf({
				tool_calls: [
					{ tool: 'classify_industry', status: 'ok', note: '{"candidates":[]}' },
					{ tool: 'draft_job_proposal', status: 'refused', note: 'budget' },
					{ tool: 'read_job' },
					{ status: 'ok' },
					'bad',
					null,
				],
			}),
		).toEqual([
			{ tool: 'classify_industry', status: 'ok', note: '{"candidates":[]}' },
			{ tool: 'draft_job_proposal', status: 'refused', note: 'budget' },
			{ tool: 'read_job', status: 'ok', note: '' },
		]);
		expect(toolCallsOf(null)).toEqual([]);
		expect(toolCallsOf({ tool_calls: 'nope' })).toEqual([]);
		expect(toolStatusVariant('ok')).toBe('ok');
		expect(toolStatusVariant('refused')).toBe('warn');
		expect(toolStatusVariant('error')).toBe('err');
		expect(toolStatusVariant('weird')).toBe('muted');

		expect(
			attachmentNamesOf(
				['a1', 'a2', 'missing', 9],
				[
					{ id: 'a1', file_name: 'shop.txt' },
					{ id: 'a2', file_name: 'notes.pdf' },
				],
			),
		).toEqual(['shop.txt', 'notes.pdf', 'file']);
		expect(attachmentNamesOf(null, [])).toEqual([]);
		expect(attachmentNamesOf(['a1'], null)).toEqual(['file']);

		expect(createdJobOf({ result: { job_key: 'care', job_label: 'Care desk' } })).toEqual({
			key: 'care',
			label: 'Care desk',
		});
		expect(createdJobOf({ result: { job_key: ' care ', job_label: '  ' } })).toEqual({
			key: 'care',
			label: '',
		});
		expect(createdJobOf({ result: {} })).toBeNull();
		expect(createdJobOf({ result: { job_key: 7 } as never })).toBeNull();
		expect(createdJobOf(null)).toBeNull();

		expect(
			journeyRunOf({
				result: { run_id: 7, job_key: 'care' },
				payload: { job_key: 'other' },
			}),
		).toEqual({ jobKey: 'care', runId: 7 });
		expect(journeyRunOf({ result: { run_id: 7 }, payload: { job_key: 'care' } })).toEqual({
			jobKey: 'care',
			runId: 7,
		});
		expect(journeyRunOf({ result: {}, payload: { job_key: 'care' } })).toBeNull();
		expect(journeyRunOf({ result: { run_id: '7', job_key: 'care' } as never, payload: {} })).toBeNull();
		expect(journeyRunOf({ result: { run_id: 7 }, payload: {} })).toBeNull();
		expect(journeyRunOf(null)).toBeNull();

		const openProposal = {
			kind: 'create_job',
			state: 'open',
			payload: {
				selection: { industry: 'retail', departments: ['industry_dept/retail/customer_service'] },
			},
		};
		expect(openCreateJobFor([openProposal], { industry: 'retail', department: 'customer_service' })).toBe(
			openProposal,
		);
		expect(openCreateJobFor([openProposal], { industry: 'retail', department: 'returns' })).toBeNull();
		expect(
			openCreateJobFor([{ ...openProposal, state: 'accepted' }], {
				industry: 'retail',
				department: 'customer_service',
			}),
		).toBeNull();
		expect(openCreateJobFor(null, { industry: 'retail', department: 'customer_service' })).toBeNull();
	});
});

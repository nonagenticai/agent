// The Job Authoring Assistant web wiring: every httpAuthoring method sends its DESIGN.md §5.5 request (JSON, one
// SSE `turn` event, or multipart `file` parts), and the page's payload helpers read proposals safely.
import { describe, expect, it } from 'vitest';
import { ApiError } from '../../src/lib/api/errors';
import { httpAuthoring } from '../../src/lib/api/http/authoring';
import type { Req } from '../../src/lib/api/http-client';
import type { SseEvent } from '../../src/lib/api/sse';
import {
	QUEUED_NOTICE,
	artifactVariant,
	confidenceText,
	evidencePairs,
	proposalKindLabel,
	proposalVariant,
	questionVariant,
	recommendationKindLabel,
	scopeLabel,
	selectionOf,
	sourceVariant,
	suggestionsOf,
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
		await c.uploadAuthoringAttachments('s1', files);
		await c.listAuthoringQuestions('s1');
		await c.acceptAuthoringProposal('p1');
		await c.analyseAuthoringPortfolio();
		expect(paths.calls).toHaveLength(8);
		expect(paths.calls.map((x) => `${x.verb} ${x.path}`)).toEqual([
			'GET /api/authoring/sessions',
			'POST /api/authoring/sessions',
			'GET /api/authoring/sessions/s%201',
			'POST /api/authoring/sessions/s1/messages',
			'POST /api/authoring/sessions/s1/attachments',
			'GET /api/authoring/sessions/s1/questions',
			'POST /api/authoring/proposals/p1/accept',
			'POST /api/authoring/portfolio/analyse',
		]);
		expect(paths.calls[1]!.opts).toEqual({ body: { title: 'Returns desk', scope: 'review' } });
		expect(paths.calls[3]!.opts).toEqual({
			body: { text: 'Sell returns', attachments: ['a1'], stream: false },
		});
		const uploaded = paths.calls[4]!.form!;
		expect(uploaded.getAll('file').map((f) => (f as File).name)).toEqual(['notes.pdf', 'call.mp3']);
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
		expect(evidencePairs(null)).toEqual([]);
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
		expect(QUEUED_NOTICE).toContain('queued');
	});
});

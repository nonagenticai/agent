// The Job Authoring Assistant over HTTP (docs/plans/job-authoring-assistant/DESIGN.md §5.5). Session-scoped calls
// take the session id (no job is in the path: a session precedes its job). A message turn answers JSON
// (`stream: false`) or one SSE event named `turn` carrying the same `{turn, session}` object (`stream: true`).
// Uploads are multipart under the field name `file`, one file part per picked file.
import type { Api } from '../client';
import { ApiError } from '../errors';
import { seg, type Req } from '../http-client';
import type { SseEvent } from '../sse';
import type { LiveMethod } from './routes';
import type { SendAuthoringMessageResponse } from '../types/authoring';

export const AUTHORING_METHODS = [
	'listAuthoringSessions',
	'createAuthoringSession',
	'getAuthoringSession',
	'sendAuthoringMessage',
	'draftAuthoringProposal',
	'uploadAuthoringAttachments',
	'listAuthoringQuestions',
	'answerAuthoringQuestion',
	'acceptAuthoringProposal',
	'analyseAuthoringPortfolio',
] as const satisfies readonly LiveMethod[];

export type AuthoringMethod = (typeof AUTHORING_METHODS)[number];

/** The answer type of `m`. */
type R<M extends keyof Api> = Awaited<ReturnType<Api[M]>>;

/** One SSE `turn` event's data as `{turn, session}`; unreadable or incomplete data is a 502 `bad_response`. */
function turnOf(e: SseEvent): SendAuthoringMessageResponse {
	try {
		const v = JSON.parse(e.data) as Partial<SendAuthoringMessageResponse> | null;
		if (v && v.turn && v.session) return v as SendAuthoringMessageResponse;
	} catch {
		/* fall through to the refusal */
	}
	throw new ApiError(502, 'bad_response', 'The stream sent an unreadable turn event.');
}

export function httpAuthoring(req: Req): Pick<Api, AuthoringMethod> {
	return {
		listAuthoringSessions: () => req<R<'listAuthoringSessions'>>('GET', '/api/authoring/sessions'),
		createAuthoringSession: (input = {}) =>
			req<R<'createAuthoringSession'>>('POST', '/api/authoring/sessions', {
				body: {
					...(input.title !== undefined ? { title: input.title } : {}),
					...(input.scope !== undefined ? { scope: input.scope } : {}),
				},
			}),
		getAuthoringSession: (id) => req<R<'getAuthoringSession'>>('GET', `/api/authoring/sessions/${seg(id)}`),
		sendAuthoringMessage: async (id, input) => {
			const body = {
				text: input.text,
				attachments: input.attachments ?? [],
				stream: input.stream === true,
			};
			if (!input.stream)
				return req<R<'sendAuthoringMessage'>>('POST', `/api/authoring/sessions/${seg(id)}/messages`, {
					body,
				});
			let result: SendAuthoringMessageResponse | null = null;
			await req.stream('POST', `/api/authoring/sessions/${seg(id)}/messages`, {
				body,
				onEvent: (e) => {
					if (e.event === 'turn') result = turnOf(e);
				},
			});
			const done = result as SendAuthoringMessageResponse | null;
			if (!done) throw new ApiError(502, 'stream_incomplete', 'The reply stream ended before it finished.');
			return done;
		},
		draftAuthoringProposal: (sessionId, input) => {
			const body: Record<string, string> = {};
			if (input.industry !== undefined) body.industry = input.industry;
			if (input.department !== undefined) body.department = input.department;
			if (input.job !== undefined) body.job = input.job;
			return req<R<'draftAuthoringProposal'>>('POST', `/api/authoring/sessions/${seg(sessionId)}/proposals`, {
				body,
			});
		},
		uploadAuthoringAttachments: (id, files) => {
			const form = new FormData();
			for (const file of files) form.append('file', file, file.name);
			return req.form<R<'uploadAuthoringAttachments'>>(
				'POST',
				`/api/authoring/sessions/${seg(id)}/attachments`,
				form,
			);
		},
		listAuthoringQuestions: (id) =>
			req<R<'listAuthoringQuestions'>>('GET', `/api/authoring/sessions/${seg(id)}/questions`),
		answerAuthoringQuestion: (sessionId, questionId, input) =>
			req<R<'answerAuthoringQuestion'>>(
				'POST',
				`/api/authoring/sessions/${seg(sessionId)}/questions/${seg(questionId)}/answer`,
				{ body: input.waive ? { waive: true } : { answer: input.answer ?? '' } },
			),
		acceptAuthoringProposal: (proposalId) =>
			req<R<'acceptAuthoringProposal'>>('POST', `/api/authoring/proposals/${seg(proposalId)}/accept`),
		analyseAuthoringPortfolio: () =>
			req<R<'analyseAuthoringPortfolio'>>('POST', '/api/authoring/portfolio/analyse'),
	};
}

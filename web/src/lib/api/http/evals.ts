// The eval platform over HTTP (0315/0316): `/api/jobs/{job}/evals…`. Job-scoped routes act in `job()` (the app's
// active job); every body is rebuilt field by field because the handlers refuse unknown fields.
import type { Api } from '../client';
import { seg, type Req } from '../http-client';
import type { EvalCaseInput, EvalInstrumentInput, EvalMetricInput } from '../types/eval';
import type { LiveMethod } from './routes';

type R<M extends keyof Api> = Awaited<ReturnType<Api[M]>>;

export const EVALS_METHODS = [
	'evalInstruments',
	'createEvalInstrument',
	'evalInstrument',
	'updateEvalInstrument',
	'evalCases',
	'createEvalCase',
	'deleteEvalCase',
	'evalMetrics',
	'createEvalMetric',
	'deleteEvalMetric',
	'drawEvalSplit',
	'evalVersions',
	'createEvalVersion',
	'evalInstrumentRuns',
	'startEvalRun',
	'evalInstrumentRun',
	'evalRunResults',
	'regradeEvalRun',
	'exportEvalRun',
	'setEvalHumanScore',
	'evalSignoffs',
	'requestEvalSignoff',
	'decideEvalSignoff',
	'evalClimbs',
	'createEvalClimb',
	'evalClimb',
	'evalClimbRound',
	'evalClimbCompare',
	'evalClimbStop',
	'evalAudits',
	'startEvalAudit',
	'evalAudit',
	'decideEvalFinding',
] as const satisfies readonly LiveMethod[];

export type EvalsMethod = (typeof EVALS_METHODS)[number];

function instrumentBody(input: EvalInstrumentInput): Record<string, unknown> {
	const out: Record<string, unknown> = { name: input.name };
	if (input.purpose !== undefined) out.purpose = input.purpose;
	if (input.subject_kind !== undefined) out.subject_kind = input.subject_kind;
	if (input.entry_point !== undefined) out.entry_point = input.entry_point;
	if (input.model_ref !== undefined) out.model_ref = input.model_ref;
	if (input.prompt_ref !== undefined) out.prompt_ref = input.prompt_ref;
	if (input.inputs_schema !== undefined) out.inputs_schema = input.inputs_schema;
	return out;
}

function caseBody(input: EvalCaseInput): Record<string, unknown> {
	const out: Record<string, unknown> = { input: input.input };
	if (input.expected !== undefined) out.expected = input.expected;
	if (input.tags !== undefined) out.tags = input.tags;
	if (input.source !== undefined) out.source = input.source;
	if (input.gold_provenance !== undefined) out.gold_provenance = input.gold_provenance;
	if (input.meta !== undefined) out.meta = input.meta;
	if (input.ordinal !== undefined) out.ordinal = input.ordinal;
	return out;
}

function metricBody(input: EvalMetricInput): Record<string, unknown> {
	const out: Record<string, unknown> = {
		key: input.key,
		role: input.role,
		kind: input.kind,
		label: input.label,
		grader_kind: input.grader_kind,
		grader: input.grader ?? {},
	};
	if (input.better !== undefined) out.better = input.better;
	if (input.unit !== undefined) out.unit = input.unit;
	if (input.rubric !== undefined) out.rubric = input.rubric;
	if (input.ordinal !== undefined) out.ordinal = input.ordinal;
	return out;
}

export function httpEvals(req: Req, job: () => string): Pick<Api, EvalsMethod> {
	const j = () => seg(job());
	return {
		evalInstruments: () => req<R<'evalInstruments'>>('GET', `/api/jobs/${j()}/evals`),
		createEvalInstrument: (input) =>
			req<R<'createEvalInstrument'>>('POST', `/api/jobs/${j()}/evals`, {
				body: instrumentBody(input),
			}),
		evalInstrument: (id) => req<R<'evalInstrument'>>('GET', `/api/jobs/${j()}/evals/${seg(id)}`),
		updateEvalInstrument: (id, patch) => {
			const body: Record<string, unknown> = {};
			for (const k of [
				'name',
				'purpose',
				'status',
				'entry_point',
				'model_ref',
				'prompt_ref',
				'inputs_schema',
			] as const) {
				if (patch[k] !== undefined) body[k] = patch[k];
			}
			return req<R<'updateEvalInstrument'>>('PATCH', `/api/jobs/${j()}/evals/${seg(id)}`, { body });
		},
		evalCases: (id) => req<R<'evalCases'>>('GET', `/api/jobs/${j()}/evals/${seg(id)}/cases`),
		createEvalCase: (id, input) =>
			req<R<'createEvalCase'>>('POST', `/api/jobs/${j()}/evals/${seg(id)}/cases`, {
				body: caseBody(input),
			}),
		deleteEvalCase: (id, caseId) =>
			req<void>('DELETE', `/api/jobs/${j()}/evals/${seg(id)}/cases/${seg(caseId)}`).then(() => undefined),
		evalMetrics: (id) => req<R<'evalMetrics'>>('GET', `/api/jobs/${j()}/evals/${seg(id)}/metrics`),
		createEvalMetric: (id, input) =>
			req<R<'createEvalMetric'>>('POST', `/api/jobs/${j()}/evals/${seg(id)}/metrics`, {
				body: metricBody(input),
			}),
		deleteEvalMetric: (id, key) =>
			req<void>('DELETE', `/api/jobs/${j()}/evals/${seg(id)}/metrics/${seg(key)}`).then(() => undefined),
		drawEvalSplit: (id, input) =>
			req<R<'drawEvalSplit'>>('POST', `/api/jobs/${j()}/evals/${seg(id)}/split`, { body: input }),
		evalVersions: (id) => req<R<'evalVersions'>>('GET', `/api/jobs/${j()}/evals/${seg(id)}/versions`),
		createEvalVersion: (id, input) =>
			req<R<'createEvalVersion'>>('POST', `/api/jobs/${j()}/evals/${seg(id)}/versions`, {
				body: input,
			}),
		evalInstrumentRuns: (id) => req<R<'evalInstrumentRuns'>>('GET', `/api/jobs/${j()}/evals/${seg(id)}/runs`),
		startEvalRun: (id, input) =>
			req<R<'startEvalRun'>>('POST', `/api/jobs/${j()}/evals/${seg(id)}/runs`, { body: input }),
		evalInstrumentRun: (id, runId) =>
			req<R<'evalInstrumentRun'>>('GET', `/api/jobs/${j()}/evals/${seg(id)}/runs/${seg(runId)}`),
		evalRunResults: (id, runId) =>
			req<R<'evalRunResults'>>('GET', `/api/jobs/${j()}/evals/${seg(id)}/runs/${seg(runId)}/results`),
		regradeEvalRun: (id, runId, input) =>
			req<R<'regradeEvalRun'>>('POST', `/api/jobs/${j()}/evals/${seg(id)}/runs/${seg(runId)}/regrade`, {
				body: input ?? {},
			}),
		exportEvalRun: (id, runId) =>
			req<R<'exportEvalRun'>>('GET', `/api/jobs/${j()}/evals/${seg(id)}/runs/${seg(runId)}/export`, {
				response: 'text',
			}),
		setEvalHumanScore: (id, runId, caseId, rep, input) => {
			const body: Record<string, unknown> = { score: input.score };
			if (input.metric !== undefined) body.metric = input.metric;
			return req<R<'setEvalHumanScore'>>(
				'POST',
				`/api/jobs/${j()}/evals/${seg(id)}/runs/${seg(runId)}/results/${seg(caseId)}/${rep}/human`,
				{ body },
			);
		},
		evalSignoffs: (id) => req<R<'evalSignoffs'>>('GET', `/api/jobs/${j()}/evals/${seg(id)}/signoffs`),
		requestEvalSignoff: (id, input) =>
			req<R<'requestEvalSignoff'>>('POST', `/api/jobs/${j()}/evals/${seg(id)}/signoffs`, {
				body: input,
			}),
		decideEvalSignoff: (id, signoffId, input) =>
			req<R<'decideEvalSignoff'>>(
				'POST',
				`/api/jobs/${j()}/evals/${seg(id)}/signoffs/${seg(signoffId)}/decide`,
				{
					body: input,
				},
			),
		evalClimbs: (id) => req<R<'evalClimbs'>>('GET', `/api/jobs/${j()}/evals/${seg(id)}/climbs`),
		createEvalClimb: (id, input) =>
			req<R<'createEvalClimb'>>('POST', `/api/jobs/${j()}/evals/${seg(id)}/climbs`, { body: input }),
		evalClimb: (id, climbId) =>
			req<R<'evalClimb'>>('GET', `/api/jobs/${j()}/evals/${seg(id)}/climbs/${seg(climbId)}`),
		evalClimbRound: (id, climbId, input) =>
			req<R<'evalClimbRound'>>('POST', `/api/jobs/${j()}/evals/${seg(id)}/climbs/${seg(climbId)}/round`, {
				body: input,
			}),
		evalClimbCompare: (id, climbId, input) =>
			req<R<'evalClimbCompare'>>('POST', `/api/jobs/${j()}/evals/${seg(id)}/climbs/${seg(climbId)}/compare`, {
				body: input,
			}),
		evalClimbStop: (id, climbId, input) =>
			req<R<'evalClimbStop'>>('POST', `/api/jobs/${j()}/evals/${seg(id)}/climbs/${seg(climbId)}/stop`, {
				body: input ?? {},
			}),
		evalAudits: (id) => req<R<'evalAudits'>>('GET', `/api/jobs/${j()}/evals/${seg(id)}/audits`),
		startEvalAudit: (id, input) =>
			req<R<'startEvalAudit'>>('POST', `/api/jobs/${j()}/evals/${seg(id)}/audits`, {
				body: input ?? {},
			}),
		evalAudit: (id, auditId) =>
			req<R<'evalAudit'>>('GET', `/api/jobs/${j()}/evals/${seg(id)}/audits/${seg(auditId)}`),
		decideEvalFinding: (id, auditId, findingId, input) =>
			req<R<'decideEvalFinding'>>(
				'POST',
				`/api/jobs/${j()}/evals/${seg(id)}/audits/${seg(auditId)}/findings/${seg(findingId)}/decide`,
				{ body: input },
			),
	};
}

// Presentation helpers for the Job Authoring Assistant page (`/admin/assistant`): labels and chip variants for the
// authoring rows, and the safe reading of a proposal's loose JSON payload (`suggestions`, `selection`,
// `waived_question_ids`). Pure — no network or Svelte state — so they are unit-tested directly.
import type {
	AuthoringAxisValue,
	AuthoringCandidate,
	AuthoringEvidence,
	AuthoringProposal,
	AuthoringRecommendation,
	AuthoringSuggestion,
} from '$lib/api/types/authoring';
import type { Role } from '$lib/api/types/core';

/** Chip colour variants (`Chip.svelte`). */
type Variant = 'ok' | 'warn' | 'err' | 'muted' | 'accent' | 'cust' | 'work' | 'tool' | 'dead';

/** What a queued media upload means (DESIGN.md §5.3): recorded as queued only — no bytes are kept and it is not readable yet. */
export const QUEUED_NOTICE =
	'Audio and video files are recorded as queued only: their file bytes are not kept or ingested yet, and the assistant cannot read them.';

export const SCOPE_LABEL: Record<string, string> = { create: 'New job', review: 'Review jobs' };
export const PROPOSAL_KIND_LABEL: Record<string, string> = {
	create_job: 'Create job',
	selection: 'Selection',
	knowledge_kind: 'Knowledge kind',
	journey_draft: 'Journey draft',
};
export const RECOMMENDATION_KIND_LABEL: Record<string, string> = {
	combine: 'Combine',
	split: 'Split',
	unbound_knowledge: 'Unbound knowledge',
	low_volume_duplicate: 'Low-volume duplicate',
};

export const scopeLabel = (scope: string): string => SCOPE_LABEL[scope] ?? scope;
export const proposalKindLabel = (kind: string): string => PROPOSAL_KIND_LABEL[kind] ?? kind;
export const recommendationKindLabel = (kind: string): string => RECOMMENDATION_KIND_LABEL[kind] ?? kind;

export function questionVariant(state: string): Variant {
	return state === 'answered' ? 'ok' : state === 'waived' ? 'muted' : state === 'asked' ? 'warn' : 'muted';
}

export function artifactVariant(state: string): Variant {
	return state === 'stored' ? 'ok' : state === 'queued' ? 'warn' : state === 'failed' ? 'err' : 'accent';
}

export function proposalVariant(state: string): Variant {
	return state === 'accepted' ? 'ok' : state === 'open' ? 'accent' : 'muted';
}

export function recommendationVariant(kind: string): Variant {
	return kind === 'combine'
		? 'accent'
		: kind === 'split'
			? 'work'
			: kind === 'unbound_knowledge'
				? 'err'
				: 'muted';
}

/** A suggestion's source badge: `platform_default` (muted) or `tenant_evidence` (tenant colour). */
export function sourceVariant(source: string): Variant {
	return source === 'tenant_evidence' ? 'cust' : 'muted';
}

/** Readable text for any payload value: strings as-is, primitive arrays joined, objects compact JSON. */
export function valueText(v: unknown): string {
	if (typeof v === 'string') return v;
	if (typeof v === 'number' || typeof v === 'boolean' || v == null) return String(v);
	if (Array.isArray(v) && v.every((x) => typeof x === 'string' || typeof x === 'number')) return v.join(', ');
	try {
		return JSON.stringify(v) ?? String(v);
	} catch {
		return String(v);
	}
}

const evidenceOf = (raw: unknown): AuthoringEvidence[] => {
	if (!Array.isArray(raw)) return [];
	return raw.flatMap((item): AuthoringEvidence[] => {
		if (!item || typeof item !== 'object') return [];
		const e = item as Partial<AuthoringEvidence>;
		if (typeof e.quote !== 'string') return [];
		return [
			{
				kind: typeof e.kind === 'string' ? e.kind : 'evidence',
				quote: e.quote,
				source: typeof e.source === 'string' ? e.source : null,
			},
		];
	});
};

/** The proposal payload's `suggestions` (empty when absent or malformed), each with its provenance. */
export function suggestionsOf(payload: Record<string, unknown> | null | undefined): AuthoringSuggestion[] {
	const raw = payload && Array.isArray(payload.suggestions) ? payload.suggestions : [];
	return raw.flatMap((item): AuthoringSuggestion[] => {
		if (!item || typeof item !== 'object') return [];
		const s = item as Partial<AuthoringSuggestion>;
		if (typeof s.field !== 'string') return [];
		return [
			{
				field: s.field,
				value: s.value,
				source: typeof s.source === 'string' ? s.source : 'platform_default',
				evidence: evidenceOf(s.evidence),
				confidence: typeof s.confidence === 'number' ? s.confidence : 0,
			},
		];
	});
}

/** The proposal's waived question ids: the derived top-level list when the proposal is given, else the
 * payload's snapshot; empty when absent. */
export function waivedIdsOf(
	payload: Record<string, unknown> | null | undefined,
	proposal?: Pick<AuthoringProposal, 'waived_question_ids'> | null,
): string[] {
	const raw =
		proposal?.waived_question_ids ??
		(payload && Array.isArray(payload.waived_question_ids) ? payload.waived_question_ids : []);
	return raw.filter((x): x is string => typeof x === 'string');
}

/** The proposal payload's `selection` when it carries one, else null. */
export function selectionOf(payload: Record<string, unknown> | null | undefined): unknown | null {
	return payload && 'selection' in payload && payload.selection != null ? payload.selection : null;
}

/** `evidence` as key/value pairs for the recommendation card (the `jobs` list renders as job chips, not JSON). */
export function evidencePairs(evidence: Record<string, unknown> | null | undefined): [string, string][] {
	if (!evidence || typeof evidence !== 'object') return [];
	return Object.entries(evidence)
		.filter(([k]) => k !== 'jobs')
		.map(([k, v]) => [k.replace(/_/g, ' '), valueText(v)]);
}

const axisValuesOf = (raw: unknown): AuthoringAxisValue[] => {
	if (!Array.isArray(raw)) return [];
	return raw.flatMap((item): AuthoringAxisValue[] => {
		if (!item || typeof item !== 'object') return [];
		const a = item as Partial<AuthoringAxisValue>;
		if (typeof a.axis !== 'string' || typeof a.value !== 'string') return [];
		return [{ axis: a.axis, value: a.value, why: typeof a.why === 'string' ? a.why : null }];
	});
};

/** The classification candidates of one turn, read safely (an absent or malformed list is empty). */
export function candidatesOfTurn(turn: { candidates?: unknown } | null | undefined): AuthoringCandidate[] {
	const raw = turn?.candidates;
	if (!Array.isArray(raw)) return [];
	return raw.flatMap((item): AuthoringCandidate[] => {
		if (!item || typeof item !== 'object') return [];
		const c = item as Partial<AuthoringCandidate>;
		if (typeof c.industry !== 'string' || typeof c.department !== 'string') return [];
		return [
			{
				industry: c.industry,
				department: c.department,
				layer_keys: Array.isArray(c.layer_keys)
					? c.layer_keys.filter((x): x is string => typeof x === 'string')
					: [],
				axis_values: axisValuesOf(c.axis_values),
				evidence: evidenceOf(c.evidence),
				confidence: typeof c.confidence === 'number' ? c.confidence : 0,
				prior_match: c.prior_match === true,
			},
		];
	});
}

/** True when the turn ran `classify_industry` successfully (even if it returned zero candidates). */
function ranClassification(turn: { tool_calls?: unknown }): boolean {
	if (!Array.isArray(turn.tool_calls)) return false;
	return turn.tool_calls.some((item) => {
		if (!item || typeof item !== 'object') return false;
		const c = item as Record<string, unknown>;
		return c.tool === 'classify_industry' && c.status === 'ok';
	});
}

/** The candidates on the latest assistant turn that carries any (empty when none did). */
export function latestCandidates(
	turns: { role?: unknown; ord?: unknown; candidates?: unknown; tool_calls?: unknown }[] | null | undefined,
): AuthoringCandidate[] {
	if (!Array.isArray(turns)) return [];
	const ordOf = (t: { ord?: unknown }) => (typeof t.ord === 'number' && Number.isFinite(t.ord) ? t.ord : 0);
	const ordered = [...turns].sort((a, b) => ordOf(a) - ordOf(b));
	for (let i = ordered.length - 1; i >= 0; i--) {
		const t = ordered[i]!;
		if (t.role !== 'assistant') continue;
		const found = candidatesOfTurn(t);
		if (found.length) return found;
		// A later successful classification with zero valid candidates supersedes older candidates.
		if (ranClassification(t)) return [];
	}
	return [];
}

/** The proposal's target line: non-empty parts joined, naming the job by key when the payload carries one. */
export function proposalTarget(
	p: Pick<AuthoringProposal, 'area' | 'page' | 'target_kind' | 'job_id' | 'payload'>,
): string {
	const parts = [p.area, p.page, p.target_kind].filter(
		(x): x is string => typeof x === 'string' && x.trim() !== '',
	);
	const rawKey = p.payload && typeof p.payload.job_key === 'string' ? p.payload.job_key.trim() : '';
	if (rawKey) parts.push(`job ${rawKey}`);
	else if (p.job_id) parts.push(`job ${p.job_id}`);
	return parts.join(' · ');
}

/** A short readable detail for selection, create-job and knowledge-kind proposals (empty for other kinds). */
export function proposalDetail(p: Pick<AuthoringProposal, 'kind' | 'payload'>): string {
	if (p.kind === 'selection' || p.kind === 'create_job') {
		const sel = selectionOf(p.payload);
		if (sel && typeof sel === 'object') {
			const s = sel as Record<string, unknown>;
			const parts: string[] = [];
			if (typeof s.industry === 'string' && s.industry.trim()) parts.push(s.industry.trim());
			if (Array.isArray(s.departments)) {
				const depts = s.departments.filter((d): d is string => typeof d === 'string' && d.trim() !== '');
				if (depts.length) parts.push(depts.join(', '));
			}
			if (parts.length) return `Selection: ${parts.join(' · ')}`;
		}
		return p.kind === 'selection' ? 'Selection' : '';
	}
	if (p.kind === 'knowledge_kind') {
		const payload = (p.payload ?? {}) as Record<string, unknown>;
		const stage = typeof payload.stage === 'string' ? payload.stage.trim() : '';
		const kind = typeof payload.kind === 'string' ? payload.kind.trim() : '';
		const target = [stage, kind].filter(Boolean).join(' · ');
		return target ? `Knowledge kind: ${target}` : 'Knowledge kind';
	}
	if (p.kind === 'journey_draft') {
		const payload = (p.payload ?? {}) as Record<string, unknown>;
		const label = typeof payload.job_label === 'string' ? payload.job_label.trim() : '';
		const key = typeof payload.job_key === 'string' ? payload.job_key.trim() : '';
		const job = label || key;
		return job ? `Journey draft: ${job}` : 'Journey draft';
	}
	return '';
}

/** One job named by a recommendation's evidence (`jobs: [{id, key, label}]`), else its raw id. */
export interface RecommendationJob {
	id: string;
	key: string;
	label: string;
}

/** The recommendation's jobs: evidence `jobs` in order when present, else its raw `job_ids`. */
export function recommendationJobs(
	rec: Pick<AuthoringRecommendation, 'job_ids' | 'evidence'>,
): RecommendationJob[] {
	const raw = rec.evidence && Array.isArray(rec.evidence.jobs) ? rec.evidence.jobs : [];
	const parsed = raw.flatMap((item): RecommendationJob[] => {
		if (!item || typeof item !== 'object') return [];
		const o = item as Record<string, unknown>;
		if (typeof o.id !== 'string' || !o.id) return [];
		return [
			{
				id: o.id,
				key: typeof o.key === 'string' && o.key ? o.key : o.id,
				label: typeof o.label === 'string' ? o.label : '',
			},
		];
	});
	if (parsed.length) return parsed;
	return (rec.job_ids ?? [])
		.filter((id): id is string => typeof id === 'string')
		.map((id) => ({
			id,
			key: id,
			label: '',
		}));
}

/** `0.82` → `82%`. */
export function confidenceText(c: number): string {
	const n = Number.isFinite(c) ? c : 0;
	return `${Math.round(Math.max(0, Math.min(1, n)) * 100)}%`;
}

/** The role that owns accepting a proposal kind (server `accept` route; tenant_admin implies all). */
export const PROPOSAL_ACCEPT_ROLE: Record<string, Role> = {
	create_job: 'tenant_admin',
	selection: 'release_manager',
	knowledge_kind: 'job_designer',
	journey_draft: 'job_designer',
};

/** The owning role for a proposal kind, or null when the kind cannot be accepted here. */
export function acceptRole(kind: string): Role | null {
	return PROPOSAL_ACCEPT_ROLE[kind] ?? null;
}

/** Every role that owns accepting at least one proposal kind (`tenant_admin` covers every kind). */
export const ACCEPT_ANY_ROLES: readonly Role[] = [...new Set(Object.values(PROPOSAL_ACCEPT_ROLE))];

/** One persisted tool call record of an assistant turn, read safely. */
export interface ToolCallItem {
	tool: string;
	status: string;
	note: string;
}

/** A turn's persisted `tool_calls` records (`{tool, status, note}`), ignoring malformed items. */
export function toolCallsOf(turn: { tool_calls?: unknown } | null | undefined): ToolCallItem[] {
	const raw = turn?.tool_calls;
	if (!Array.isArray(raw)) return [];
	return raw.flatMap((item): ToolCallItem[] => {
		if (!item || typeof item !== 'object') return [];
		const o = item as Record<string, unknown>;
		if (typeof o.tool !== 'string' || !o.tool.trim()) return [];
		return [
			{
				tool: o.tool,
				status: typeof o.status === 'string' && o.status ? o.status : 'ok',
				note: typeof o.note === 'string' ? o.note : '',
			},
		];
	});
}

/** Chip variant for a tool call's status (`ok`, `refused`, `error`). */
export function toolStatusVariant(status: string): Variant {
	return status === 'ok' ? 'ok' : status === 'refused' ? 'warn' : status === 'error' ? 'err' : 'muted';
}

/** A started journey generator run read from a proposal result (`{run_id, job_key}`). */
export interface JourneyRunRef {
	jobKey: string;
	runId: number;
}

/** The created job a `create_job` proposal records in `result` (`{job_key, job_label}`), or null. */
export interface CreatedJobRef {
	key: string;
	label: string;
}

/** The `{job_key, job_label}` a `create_job` proposal persists in `result` (null when absent). */
export function createdJobOf(p: Pick<AuthoringProposal, 'result'> | null | undefined): CreatedJobRef | null {
	const result = p?.result && typeof p.result === 'object' ? (p.result as Record<string, unknown>) : {};
	const key = typeof result.job_key === 'string' ? result.job_key.trim() : '';
	if (!key) return null;
	const label = typeof result.job_label === 'string' ? result.job_label.trim() : '';
	return { key, label };
}

/** The `{run_id, job_key}` a `journey_draft` proposal records in `result` (null otherwise). */
export function journeyRunOf(
	p: Pick<AuthoringProposal, 'result' | 'payload'> | null | undefined,
): JourneyRunRef | null {
	const result = p?.result && typeof p.result === 'object' ? (p.result as Record<string, unknown>) : {};
	const runId = typeof result.run_id === 'number' && Number.isFinite(result.run_id) ? result.run_id : null;
	if (runId === null) return null;
	const payload = p?.payload && typeof p.payload === 'object' ? p.payload : {};
	const rawKey = result.job_key ?? payload.job_key;
	const jobKey = typeof rawKey === 'string' ? rawKey.trim() : '';
	if (!jobKey) return null;
	return { jobKey, runId };
}

/** The file names of a turn's attachment ids, falling back to `file` for an unknown id. */
export function attachmentNamesOf(
	attachments: unknown,
	artifacts: { id: string; file_name: string }[] | null | undefined,
): string[] {
	if (!Array.isArray(attachments)) return [];
	const names = new Map((artifacts ?? []).map((a) => [a.id, a.file_name]));
	return attachments.flatMap((id) => (typeof id === 'string' ? [names.get(id) ?? 'file'] : []));
}

const departmentMatches = (selected: string, candidate: string): boolean => {
	const leaf = candidate.split('/').pop() ?? candidate;
	return (
		selected === candidate || selected.endsWith(`/${candidate}`) || (selected.split('/').pop() ?? '') === leaf
	);
};

/** The open `create_job` proposal already drafted for this classification candidate, if any. */
export function openCreateJobFor(
	proposals: Pick<AuthoringProposal, 'kind' | 'state' | 'payload'>[] | null | undefined,
	candidate: Pick<AuthoringCandidate, 'industry' | 'department'>,
): Pick<AuthoringProposal, 'kind' | 'state' | 'payload'> | null {
	if (!Array.isArray(proposals)) return null;
	for (const p of proposals) {
		if (p.kind !== 'create_job' || p.state !== 'open') continue;
		const sel = selectionOf(p.payload);
		if (!sel || typeof sel !== 'object') continue;
		const s = sel as Record<string, unknown>;
		if (typeof s.industry !== 'string' || s.industry !== candidate.industry) continue;
		const depts = Array.isArray(s.departments)
			? s.departments.filter((d): d is string => typeof d === 'string')
			: [];
		if (depts.some((d) => departmentMatches(d, candidate.department))) return p;
	}
	return null;
}

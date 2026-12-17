// Presentation helpers for the Job Authoring Assistant page (`/admin/assistant`): labels and chip variants for the
// authoring rows, and the safe reading of a proposal's loose JSON payload (`suggestions`, `selection`,
// `waived_question_ids`). Pure — no network or Svelte state — so they are unit-tested directly.
import type { AuthoringEvidence, AuthoringProposal, AuthoringSuggestion } from '$lib/api/types/authoring';

/** Chip colour variants (`Chip.svelte`). */
type Variant = 'ok' | 'warn' | 'err' | 'muted' | 'accent' | 'cust' | 'work' | 'tool' | 'dead';

/** What a queued media upload means (DESIGN.md §5.3): stored now, readable once a slot exists. */
export const QUEUED_NOTICE =
	'Audio and video files are stored now and recorded queued: they wait for an OCR, vision or transcribe slot before the assistant can read them.';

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

/** `evidence` as key/value pairs for the recommendation card. */
export function evidencePairs(evidence: Record<string, unknown> | null | undefined): [string, string][] {
	if (!evidence || typeof evidence !== 'object') return [];
	return Object.entries(evidence).map(([k, v]) => [k.replace(/_/g, ' '), valueText(v)]);
}

/** `0.82` → `82%`. */
export function confidenceText(c: number): string {
	const n = Number.isFinite(c) ? c : 0;
	return `${Math.round(Math.max(0, Math.min(1, n)) * 100)}%`;
}

/** True when a proposal is still open (may be accepted). */
export const isOpenProposal = (p: Pick<AuthoringProposal, 'state'>): boolean => p.state === 'open';

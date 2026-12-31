// The eval platform (`/api/jobs/{job}/evals…`): versioned eval instruments, cases (the answer key is write-only —
// the case view reports `expected_present` only), metrics, versions, runs with a derived report, sign-offs,
// climbs and audits.

export type EvalSubjectKind =
	'scripted' | 'chat_turn' | 'gate_point' | 'prompt' | 'instructions' | 'knowledge_retrieval' | 'release';

export type EvalGraderKind = 'deterministic' | 'rubric' | 'pairwise' | 'gate_judge' | 'human' | 'none';

export const EVAL_SUBJECT_KINDS: EvalSubjectKind[] = [
	'scripted',
	'chat_turn',
	'gate_point',
	'prompt',
	'instructions',
	'knowledge_retrieval',
	'release',
];

export const EVAL_WIRED_SUBJECTS: EvalSubjectKind[] = ['scripted', 'chat_turn', 'gate_point'];

export const EVAL_GRADER_KINDS: EvalGraderKind[] = [
	'deterministic',
	'rubric',
	'pairwise',
	'gate_judge',
	'human',
	'none',
];

export const EVAL_SIGNAL_GATES = ['eval_inputs', 'eval_grading'] as const;
export const EVAL_RECORD_GATES = ['eval_cost', 'eval_harness'] as const;

export interface EvalInstrument {
	id: string;
	job_id: string;
	name: string;
	purpose: string;
	subject_kind: EvalSubjectKind;
	entry_point: string;
	model_ref: string;
	prompt_ref: string;
	inputs_schema: Record<string, unknown>;
	status: string;
	current_version_id: string | null;
	split_sha256: string | null;
	split_locked_at: string | null;
	created_by: string;
	created_at: string;
	updated_at: string;
}

export interface EvalInstrumentInput {
	name: string;
	purpose?: string;
	subject_kind?: EvalSubjectKind;
	entry_point?: string;
	model_ref?: string;
	prompt_ref?: string;
	inputs_schema?: Record<string, unknown>;
}

export interface EvalCase {
	id: string;
	instrument_id: string;
	ordinal: number;
	input: Record<string, unknown>;
	tags: string[];
	source: string;
	gold_provenance: string;
	split: string;
	meta: Record<string, unknown>;
	expected_present: boolean;
	created_at: string;
	updated_at: string;
}

export interface EvalCaseInput {
	input: Record<string, unknown>;
	expected?: unknown;
	tags?: string[];
	source?: string;
	gold_provenance?: string;
	meta?: Record<string, unknown>;
	ordinal?: number;
}

export interface EvalMetric {
	id: string;
	instrument_id: string;
	key: string;
	role: string;
	kind: string;
	better: string;
	label: string;
	unit: string | null;
	grader_kind: EvalGraderKind;
	grader: Record<string, unknown>;
	rubric: string | null;
	ordinal: number;
}

export interface EvalMetricInput {
	key: string;
	role: 'quality' | 'perf';
	kind: 'binary' | 'judge' | 'float';
	better?: 'higher' | 'lower';
	label: string;
	unit?: string;
	grader_kind: EvalGraderKind;
	grader?: Record<string, unknown>;
	rubric?: string;
	ordinal?: number;
}

export interface EvalSplitResult {
	instrument_id: string;
	split_sha256: string;
	per_tag: Array<{ tag: string; total: number; train: number; test: number }>;
	train: number;
	test: number;
	total: number;
}

export interface EvalVersion {
	id: string;
	instrument_id: string;
	ordinal: number;
	digest: string;
	split_sha256: string | null;
	split_locked_at: string | null;
	prices: Record<string, unknown>;
	environment_pins: Record<string, unknown>;
	note: string;
	created_by: string;
	created_at: string;
}

export interface EvalRun {
	id: string;
	instrument_id: string;
	version_id: string;
	variant: string;
	round: number;
	mode: string;
	reps: number;
	case_count: number;
	status: string;
	change_md: string | null;
	change_patch: string | null;
	candidate_ref: string | null;
	summary: Record<string, unknown>;
	narrative_md: string | null;
	environment: Record<string, unknown>;
	instrument_digest: string | null;
	noise_floor: number | null;
	cost_ceiling_cents: number | null;
	created_by: string;
	created_at: string;
	started_at: string | null;
	finished_at: string | null;
	updated_at: string;
}

export interface EvalMetricStat {
	key: string;
	label: string;
	role: string;
	kind: string;
	better: string;
	unit: string | null;
	n: number;
	missing: number;
	mean: number | null;
	ci_low: number | null;
	ci_high: number | null;
}

export interface EvalGroupStat {
	group: string;
	n: number;
	metrics: EvalMetricStat[];
}

export interface EvalCost {
	unit: string;
	subject: number;
	judge: number;
	failed: number;
	total: number;
	unpriced: number;
}

export interface EvalReport {
	run_id: string;
	instrument_id: string;
	version_id: string;
	variant: string;
	status: string;
	reps: number;
	cases: number;
	graded: number;
	truncated: number;
	pending_label: number;
	errors: { total: number; failed_slots: number; by_class: Record<string, number> };
	metrics: EvalMetricStat[];
	perf: EvalMetricStat[];
	per_tag: EvalGroupStat[];
	per_split: EvalGroupStat[];
	noise_floor: number | null;
	headroom: number | null;
	cost: EvalCost;
}

export interface EvalAttempt {
	id: string;
	case_id: string;
	rep: number;
	attempt: number;
	failure_class: string;
	message: string;
	usage: Record<string, unknown> | null;
	created_at: string;
}

export interface EvalRunDetail {
	run: EvalRun;
	report: EvalReport;
	attempts: EvalAttempt[];
}

export interface EvalResultRow {
	case_id: string;
	rep: number;
	status: string;
	grade: Record<string, number>;
	explanation: Record<string, unknown>;
	served_model: string;
	usage: Record<string, unknown>;
	latency_ms: number;
	human_score: number | null;
	split: string;
	tag: string | null;
	created_at: string;
}

export interface EvalResults {
	run_id: string;
	items: EvalResultRow[];
	held_out_hidden: number;
}

export interface EvalRunInput {
	version_id?: string;
	variant?: string;
	reps?: number;
	mode?: 'pilot' | 'full';
	cost_ceiling_cents?: number;
}

export interface EvalRegradeResult {
	run: EvalRun;
	variant: string;
	regradable_slots: number;
	not_regradable: Array<Record<string, unknown>>;
}

export interface EvalSignoff {
	id: string;
	instrument_id: string;
	version_id: string | null;
	climb_id: string | null;
	run_id: string | null;
	gate: string;
	status: string;
	artifact_sha256: string;
	requested_by: string;
	requested_at: string;
	note: string;
	decided_by: string | null;
	decided_at: string | null;
	decision_note: string | null;
}

export interface EvalClimb {
	id: string;
	instrument_id: string;
	version_id: string;
	goal: Record<string, unknown>;
	direction: string;
	reps: number;
	stopping: string;
	plateau_k: number;
	max_rounds: number | null;
	delta: number;
	off_limits: string[];
	approve_each_round: boolean;
	cost_ceiling_cents: number | null;
	current_round: number;
	best_round: number | null;
	best_test_score: number | null;
	status: string;
	narrative_md: string | null;
	created_by: string;
	created_at: string;
	updated_at: string;
}

export interface EvalClimbDetail extends EvalClimb {
	rounds: Array<{
		round: number;
		run_id: string;
		variant: string;
		status: string;
		summary: Record<string, unknown>;
		change_md: string | null;
	}>;
}

export interface EvalClimbInput {
	goal: { target: string; direction?: 'higher' | 'lower'; hold?: Array<Record<string, unknown>> };
	stopping?: 'plateau' | 'rounds' | 'manual';
	plateau_k?: number;
	rounds?: number;
	reps?: number;
	delta: number;
	off_limits?: string[];
	approve_each_round?: boolean;
	cost_ceiling_cents?: number;
	version_id?: string;
}

export type EvalClimbCompare = Record<string, unknown>;

export type EvalClimbRoundResult = Record<string, unknown>;

export interface EvalChecklistItem {
	key: string;
	status: string;
	detail: Record<string, unknown>;
}

export interface EvalAudit {
	id: string;
	instrument_id: string;
	version_id: string;
	instrument_digest: string;
	status: string;
	checklist: EvalChecklistItem[];
	controls: Record<string, unknown>;
	summary: Record<string, unknown>;
	created_by: string;
	created_at: string;
}

export interface EvalFinding {
	id: string;
	audit_id: string;
	instrument_id: string;
	code: string;
	severity: string;
	message: string;
	detail: Record<string, unknown>;
	decision: string;
	decided_by: string | null;
	decided_at: string | null;
	decision_note: string | null;
	created_at: string;
}

export interface EvalAuditDetail {
	audit: EvalAudit;
	findings: EvalFinding[];
}

export interface EvalHumanScore {
	run_id: string;
	case_id: string;
	rep: number;
	status: string;
	metric: string;
	human_score: number;
	grade: Record<string, number>;
	explanation: Record<string, unknown>;
}

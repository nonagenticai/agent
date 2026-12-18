// Job Authoring Assistant — wire shapes of the `/api/authoring/...` routes (docs/plans/job-authoring-assistant/
// DESIGN.md §5.5), mirroring crates/agent-api/src/authoring/types.rs (snake_case). The assistant writes only the
// `authoring_*` rows; accepting a proposal calls the ordinary job-configuration handler.

import type { JobSummary } from './core';

/** `authoring_session.scope`: a new-job conversation or a review of existing jobs. */
export type AuthoringScope = 'create' | 'review';
/** `authoring_turn.role` (the admin's own turn, or the assistant's reply). */
export type AuthoringTurnRole = 'admin' | 'assistant';
/** `authoring_question.state`. */
export type AuthoringQuestionState = 'asked' | 'answered' | 'waived';
/** `authoring_artifact.state`: ingesting/stored are inline documents; queued is a metadata-only terminal record
 * (bytes are not kept; no promotion path). */
export type AuthoringArtifactState = 'ingesting' | 'stored' | 'queued' | 'failed';
/** `authoring_proposal.state`. */
export type AuthoringProposalState = 'open' | 'accepted' | 'dismissed';
/** `authoring_proposal.kind`. */
export type AuthoringProposalKind = 'create_job' | 'selection' | 'knowledge_kind' | 'journey_draft';
/** `authoring_recommendation.kind`. */
export type AuthoringRecommendationKind = 'combine' | 'split' | 'unbound_knowledge' | 'low_volume_duplicate';
/** Where a suggested configuration value came from (`authoring_proposal.payload`). */
export type AuthoringSuggestionSource = 'platform_default' | 'tenant_evidence';

/** One row of `authoring_session`. */
export interface AuthoringSession {
	id: string;
	tenant_id: string;
	created_by: string;
	title: string;
	scope: AuthoringScope | string;
	leaf_store_id: string | null;
	provider: unknown | null;
	created_at: string;
	updated_at: string;
}

/** One row of `authoring_turn` — the chat log. */
export interface AuthoringTurn {
	id: string;
	tenant_id: string;
	session_id: string;
	ord: number;
	role: AuthoringTurnRole | string;
	text: string;
	attachments: string[];
	tool_calls: unknown[];
	/** Ranked industry/department candidates from a `classify_industry` turn (empty on other turns). */
	candidates: AuthoringCandidate[];
	tokens_in: number;
	tokens_out: number;
	provider: string | null;
	model: string | null;
	funding: string | null;
	created_at: string;
}

/** One row of `authoring_question` — a doubt the assistant asked about. */
export interface AuthoringQuestion {
	id: string;
	tenant_id: string;
	session_id: string;
	field: string;
	prompt: string;
	blocking: boolean;
	state: AuthoringQuestionState | string;
	answer: string | null;
	answered_by: string | null;
	answered_at: string | null;
	created_at: string;
}

/** One row of `authoring_artifact` — an uploaded chat file. */
export interface AuthoringArtifact {
	id: string;
	tenant_id: string;
	session_id: string;
	file_name: string;
	ext: string;
	bytes: number;
	content_type: string | null;
	state: AuthoringArtifactState | string;
	strata_ingest_job_id: string | null;
	leaf_store_id: string | null;
	document_ids: string[];
	topic_keys: string[];
	passages: unknown;
	error: string | null;
	created_at: string;
	updated_at: string;
}

/** Persisted `authoring_proposal.result` fields the UI reads (other keys may be present). */
export interface AuthoringProposalResult {
	/** Started tenant generator run id (`journey_draft`). */
	run_id?: number;
	/** Job key the generator run belongs to (`journey_draft`) or the created job (`create_job`). */
	job_key?: string;
	/** Created job label (`create_job`). */
	job_label?: string;
	[key: string]: unknown;
}

/** One row of `authoring_proposal` — a configuration the admin may accept. */
export interface AuthoringProposal {
	id: string;
	tenant_id: string;
	session_id: string;
	job_id: string | null;
	kind: AuthoringProposalKind | string;
	area: string;
	page: string;
	target_kind: string;
	/** Blocking questions of the session still `asked` (derived at read); non-empty blocks accept. */
	open_question_ids: string[];
	/** Questions the admin waived (`state = 'waived'`, derived at read). */
	waived_question_ids: string[];
	payload: Record<string, unknown>;
	/**
	 * What accepting the proposal produced (server default `{}`): `{run_id, job_key}` for an accepted
	 * `journey_draft`, `{job_key, job_label}` for an accepted `create_job`.
	 */
	result?: AuthoringProposalResult;
	state: AuthoringProposalState | string;
	accepted_by: string | null;
	accepted_at: string | null;
	ledger_id: number | null;
	created_at: string;
}

/** One row of `authoring_recommendation` — read-only portfolio advice. */
export interface AuthoringRecommendation {
	id: string;
	tenant_id: string;
	kind: AuthoringRecommendationKind | string;
	job_ids: string[];
	evidence: Record<string, unknown>;
	status: string;
	created_at: string;
	updated_at: string;
}

/** A quoted piece of evidence for a classification or suggestion. */
export interface AuthoringEvidence {
	kind: string;
	quote: string;
	source?: string | null;
}

/** One fired business-model axis value for a classification candidate. */
export interface AuthoringAxisValue {
	axis: string;
	value: string;
	why?: string | null;
}

/** A ranked industry/department classification candidate (mirrors `authoring::types::Candidate`). */
export interface AuthoringCandidate {
	industry: string;
	department: string;
	layer_keys: string[];
	axis_values: AuthoringAxisValue[];
	evidence: AuthoringEvidence[];
	confidence: number;
	/** True when the candidate agrees with the tenant's company-profile industry. */
	prior_match: boolean;
}

/** One suggested job-configuration value, with its provenance (`authoring_proposal.payload.suggestions`). */
export interface AuthoringSuggestion {
	field: string;
	value: unknown;
	source: AuthoringSuggestionSource | string;
	evidence?: AuthoringEvidence[];
	confidence: number;
}

/**
 * `POST /api/authoring/sessions/{id}/proposals` body. A create candidate pick sends `industry` + `department`;
 * a `review`-scope session requires `job` (the existing job key) and drafts proposals for that job.
 */
export interface DraftAuthoringProposalInput {
	industry?: string;
	department?: string;
	/** Job key a `review`-scope session targets (required in review scope; ignored in create scope — the engine
	 * tool can target existing jobs). */
	job?: string;
}

/** `POST /api/authoring/sessions/{id}/proposals` answer: the stored proposal and the refreshed session view. */
export interface DraftAuthoringProposalResponse {
	proposal: AuthoringProposal;
	session: SessionView;
}

/** `GET /api/authoring/sessions/{id}` payload. */
export interface SessionView {
	session: AuthoringSession;
	turns: AuthoringTurn[];
	questions: AuthoringQuestion[];
	artifacts: AuthoringArtifact[];
	proposals: AuthoringProposal[];
	/**
	 * True only when at least one proposal exists and no blocking question is `asked`
	 * (a session without a proposal yet is not complete).
	 */
	complete: boolean;
	open_question_ids: string[];
	waived_question_ids: string[];
}

/** `GET /api/authoring/sessions`. */
export interface AuthoringSessionsResponse {
	sessions: AuthoringSession[];
}

/** `POST /api/authoring/sessions` body. */
export interface CreateAuthoringSession {
	title?: string;
	scope?: AuthoringScope;
}

/** `POST /api/authoring/sessions/{id}/messages` body. */
export interface SendAuthoringMessageInput {
	text: string;
	attachments?: string[];
	stream?: boolean;
}

/** `POST /api/authoring/sessions/{id}/messages` answer (JSON, or the data of the SSE `turn` event). */
export interface SendAuthoringMessageResponse {
	turn: AuthoringTurn;
	session: SessionView;
}

/** `POST /api/authoring/sessions/{id}/attachments` answer (multipart field `file`, one or more). */
export interface AuthoringAttachmentsResponse {
	artifacts: AuthoringArtifact[];
}

/** `GET /api/authoring/sessions/{id}/questions`. */
export interface AuthoringQuestionsResponse {
	questions: AuthoringQuestion[];
}

/** `POST /api/authoring/sessions/{id}/questions/{q}/answer` body: `{answer}` or `{waive: true}`. */
export interface AnswerAuthoringQuestionInput {
	answer?: string;
	waive?: boolean;
}

/** `POST /api/authoring/sessions/{id}/questions/{q}/answer` answer. */
export interface AnswerAuthoringQuestionResponse {
	question: AuthoringQuestion;
}

/** `POST /api/authoring/proposals/{id}/accept` answer: the stored proposal and what accepting produced. */
export interface AcceptAuthoringProposalResponse {
	proposal: AuthoringProposal;
	/** The created job summary (create_job proposals only). */
	job?: JobSummary;
	draft_rev?: number;
	draft_ledger_id?: number;
	/** The started tenant generator run id (`journey_draft` proposals only). */
	run_id?: number;
	/** The job the started generator run belongs to (`journey_draft` proposals only). */
	job_key?: string;
	/** The tenant generator run detail (`journey_draft` proposals only). */
	run?: unknown;
}

/** `POST /api/authoring/portfolio/analyse` answer. */
export interface AuthoringPortfolioResponse {
	recommendations: AuthoringRecommendation[];
}

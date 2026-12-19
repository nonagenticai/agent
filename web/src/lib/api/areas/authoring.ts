// The `AuthoringApi` contract: the Job Authoring Assistant routes (docs/plans/job-authoring-assistant/DESIGN.md §5.5).
// Reads are open to any tenant member; creating a session, messaging, uploading, answering and the portfolio
// analysis need tenant_admin. Accepting a proposal needs the role that owns its kind (tenant_admin implies it) and
// writes through the ordinary job-configuration handler.
import type {
	AcceptAuthoringProposalResponse,
	AnswerAuthoringQuestionInput,
	AnswerAuthoringQuestionResponse,
	AuthoringAttachmentsResponse,
	AuthoringPortfolioResponse,
	AuthoringQuestionsResponse,
	AuthoringSession,
	AuthoringSessionsResponse,
	CreateAuthoringSession,
	DraftAuthoringProposalInput,
	DraftAuthoringProposalResponse,
	SendAuthoringMessageInput,
	SendAuthoringMessageResponse,
	SessionView,
} from '$lib/api/types/authoring';

export type AuthoringApi = {
	/** `GET /api/authoring/sessions` — the tenant's authoring sessions, newest first. */
	listAuthoringSessions(): Promise<AuthoringSessionsResponse>;
	/**
	 * `POST /api/authoring/sessions` `{title?, scope?}` (tenant_admin) — a new session; `scope` is `create` (default)
	 * or `review`. Answers the stored session.
	 */
	createAuthoringSession(input?: CreateAuthoringSession): Promise<AuthoringSession>;
	/** `GET /api/authoring/sessions/{id}` — the whole session view: turns, questions, artifacts, proposals and whether it is complete. */
	getAuthoringSession(id: string): Promise<SessionView>;
	/**
	 * `POST /api/authoring/sessions/{id}/messages` `{text, attachments[], stream}` (tenant_admin) — one admin turn and
	 * the assistant's reply. `stream: false` answers JSON `{turn, session}`; `stream: true` answers one SSE `turn`
	 * event carrying the same object. Blank text is accepted with an attachment; 422 `empty_message` without one.
	 */
	sendAuthoringMessage(id: string, input: SendAuthoringMessageInput): Promise<SendAuthoringMessageResponse>;
	/**
	 * `POST /api/authoring/sessions/{id}/proposals` `{industry, department}` or `{job}` (tenant_admin) — drafts a
	 * `create_job` proposal from the chosen classification candidate, or (in a `review` session; `job` required)
	 * selection/knowledge-kind/journey-draft proposals for that existing job. Answers the stored proposal and the
	 * refreshed session view.
	 */
	draftAuthoringProposal(
		sessionId: string,
		input: DraftAuthoringProposalInput,
	): Promise<DraftAuthoringProposalResponse>;
	/**
	 * `POST /api/authoring/sessions/{id}/attachments` multipart `file` (tenant_admin, one or more files of the 28
	 * ingestible types) — uploads become artifacts: inline documents are ingested into the session's leaf store,
	 * media (mp3/wav/flac/ogg/m4a/mp4/webm) is recorded `queued`. Answers the stored artifacts.
	 */
	uploadAuthoringAttachments(id: string, files: File[]): Promise<AuthoringAttachmentsResponse>;
	/** `GET /api/authoring/sessions/{id}/questions` — the session's doubts (asked, answered, waived), oldest first. */
	listAuthoringQuestions(id: string): Promise<AuthoringQuestionsResponse>;
	/**
	 * `POST /api/authoring/sessions/{id}/questions/{q}/answer` `{answer}` or `{waive: true}` (tenant_admin) — answers
	 * a doubt or records it waived (never silently dropped). Answers the updated question.
	 */
	answerAuthoringQuestion(
		sessionId: string,
		questionId: string,
		input: AnswerAuthoringQuestionInput,
	): Promise<AnswerAuthoringQuestionResponse>;
	/**
	 * `POST /api/authoring/proposals/{id}/accept` (the owning handler's role; tenant_admin implies it) — writes the
	 * proposal through the ordinary handler (create job / selection target / knowledge bind), or starts a tenant
	 * generator run for a `journey_draft`, and marks it accepted.
	 */
	acceptAuthoringProposal(proposalId: string): Promise<AcceptAuthoringProposalResponse>;
	/** `POST /api/authoring/portfolio/analyse` (tenant_admin) — read-only split/combine advice over the tenant's jobs. */
	analyseAuthoringPortfolio(): Promise<AuthoringPortfolioResponse>;
};

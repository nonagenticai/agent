// The `EvalsApi` contract: the eval platform under `/api/jobs/{job}/evals…` (0315/0316).
import type { TextFile } from '$lib/api/http-client';
import type {
	EvalAudit,
	EvalAuditDetail,
	EvalCase,
	EvalCaseInput,
	EvalClimb,
	EvalClimbCompare,
	EvalClimbDetail,
	EvalClimbInput,
	EvalClimbRoundResult,
	EvalFinding,
	EvalHumanScore,
	EvalInstrument,
	EvalInstrumentInput,
	EvalMetric,
	EvalMetricInput,
	EvalRegradeResult,
	EvalResults,
	EvalRun,
	EvalRunDetail,
	EvalRunInput,
	EvalSignoff,
	EvalSplitResult,
	EvalVersion,
} from '$lib/api/types/eval';

export type EvalsApi = {
	/** `GET /api/jobs/{job}/evals` — the job's eval instruments. */
	evalInstruments(): Promise<{ items: EvalInstrument[] }>;
	/** `POST /api/jobs/{job}/evals` — create an instrument (job_designer). 422 `invalid_name`, `invalid_subject_kind`. */
	createEvalInstrument(input: EvalInstrumentInput): Promise<EvalInstrument>;
	/** `GET /api/jobs/{job}/evals/{id}` — one instrument. */
	evalInstrument(id: string): Promise<EvalInstrument>;
	/** `PATCH /api/jobs/{job}/evals/{id}` — update an instrument's fields (job_designer). */
	updateEvalInstrument(
		id: string,
		patch: Partial<EvalInstrumentInput> & { status?: string },
	): Promise<EvalInstrument>;
	/** `GET /api/jobs/{job}/evals/{id}/cases` — the instrument's cases (the answer key is write-only). */
	evalCases(id: string): Promise<{ items: EvalCase[] }>;
	/** `POST /api/jobs/{job}/evals/{id}/cases` — add a case (job_designer). */
	createEvalCase(id: string, input: EvalCaseInput): Promise<EvalCase>;
	/** `DELETE /api/jobs/{job}/evals/{id}/cases/{case_id}` — delete a case (job_designer). */
	deleteEvalCase(id: string, caseId: string): Promise<void>;
	/** `GET /api/jobs/{job}/evals/{id}/metrics` — the instrument's metrics. */
	evalMetrics(id: string): Promise<{ items: EvalMetric[] }>;
	/** `POST /api/jobs/{job}/evals/{id}/metrics` — add a metric (job_designer). */
	createEvalMetric(id: string, input: EvalMetricInput): Promise<EvalMetric>;
	/** `DELETE /api/jobs/{job}/evals/{id}/metrics/{key}` — delete a metric (job_designer). */
	deleteEvalMetric(id: string, key: string): Promise<void>;
	/** `POST /api/jobs/{job}/evals/{id}/split` — draw and lock the stratified split once (job_designer). */
	drawEvalSplit(id: string, input: { seed?: string; train_ratio?: number }): Promise<EvalSplitResult>;
	/** `GET /api/jobs/{job}/evals/{id}/versions` — the frozen instrument versions. */
	evalVersions(id: string): Promise<{ items: EvalVersion[] }>;
	/** `POST /api/jobs/{job}/evals/{id}/versions` — freeze the current rows into a version (job_designer). */
	createEvalVersion(
		id: string,
		input: { note?: string; prices?: Record<string, unknown>; environment_pins?: Record<string, unknown> },
	): Promise<EvalVersion>;
	/** `GET /api/jobs/{job}/evals/{id}/runs` — the instrument's runs. */
	evalInstrumentRuns(id: string): Promise<{ items: EvalRun[] }>;
	/** `POST /api/jobs/{job}/evals/{id}/runs` — start (or resume) a run inline (job_designer). */
	startEvalRun(id: string, input: EvalRunInput): Promise<EvalRun>;
	/** `GET /api/jobs/{job}/evals/{id}/runs/{run_id}` — a run with its derived report and failed attempts. */
	evalInstrumentRun(id: string, runId: string): Promise<EvalRunDetail>;
	/** `GET /api/jobs/{job}/evals/{id}/runs/{run_id}/results` — the run's result rows (test rows gated). */
	evalRunResults(id: string, runId: string): Promise<EvalResults>;
	/** `POST /api/jobs/{job}/evals/{id}/runs/{run_id}/regrade` — regrade stored traces under the current version (job_designer). */
	regradeEvalRun(id: string, runId: string, input?: { change_md?: string }): Promise<EvalRegradeResult>;
	/** `GET /api/jobs/{job}/evals/{id}/runs/{run_id}/export` — the run, results and traces as JSONL (answer key never exported). */
	exportEvalRun(id: string, runId: string): Promise<TextFile>;
	/** `POST /api/jobs/{job}/evals/{id}/runs/{run_id}/results/{case_id}/{rep}/human` — score a pending_label result (job_designer). */
	setEvalHumanScore(
		id: string,
		runId: string,
		caseId: string,
		rep: number,
		input: { score: number; metric?: string },
	): Promise<EvalHumanScore>;
	/** `GET /api/jobs/{job}/evals/{id}/signoffs` — the instrument's sign-offs. */
	evalSignoffs(id: string): Promise<{ items: EvalSignoff[] }>;
	/** `POST /api/jobs/{job}/evals/{id}/signoffs` — request a sign-off at the current digest (job_designer). */
	requestEvalSignoff(
		id: string,
		input: { gate: string; note?: string; version_id?: string },
	): Promise<EvalSignoff>;
	/** `POST /api/jobs/{job}/evals/{id}/signoffs/{sid}/decide` — a tenant admin (person only) approves or rejects a sign-off. */
	decideEvalSignoff(
		id: string,
		signoffId: string,
		input: { decision: 'approve' | 'reject'; note?: string },
	): Promise<EvalSignoff>;
	/** `GET /api/jobs/{job}/evals/{id}/climbs` — the instrument's climbs. */
	evalClimbs(id: string): Promise<{ items: EvalClimb[] }>;
	/** `POST /api/jobs/{job}/evals/{id}/climbs` — start a climb (job_designer). */
	createEvalClimb(id: string, input: EvalClimbInput): Promise<EvalClimb>;
	/** `GET /api/jobs/{job}/evals/{id}/climbs/{cid}` — one climb with its rounds. */
	evalClimb(id: string, climbId: string): Promise<EvalClimbDetail>;
	/** `POST /api/jobs/{job}/evals/{id}/climbs/{cid}/round` — propose or resume a round (job_designer). */
	evalClimbRound(id: string, climbId: string, input: Record<string, unknown>): Promise<EvalClimbRoundResult>;
	/** `POST /api/jobs/{job}/evals/{id}/climbs/{cid}/compare` — paired McNemar comparison of two runs (job_designer). */
	evalClimbCompare(
		id: string,
		climbId: string,
		input: { a_run_id: string; b_run_id: string; metric?: string; threshold?: number },
	): Promise<EvalClimbCompare>;
	/** `POST /api/jobs/{job}/evals/{id}/climbs/{cid}/stop` — stop the climb and write its narrative (job_designer). */
	evalClimbStop(id: string, climbId: string, input?: { reason?: string }): Promise<EvalClimb>;
	/** `GET /api/jobs/{job}/evals/{id}/audits` — the instrument's audits, newest first. */
	evalAudits(id: string): Promise<{ items: EvalAudit[] }>;
	/** `POST /api/jobs/{job}/evals/{id}/audits` — run the checklist and controls against a version (job_designer). */
	startEvalAudit(id: string, input?: { version_id?: string }): Promise<EvalAuditDetail>;
	/** `GET /api/jobs/{job}/evals/{id}/audits/{aid}` — one audit and its findings. */
	evalAudit(id: string, auditId: string): Promise<EvalAuditDetail>;
	/** `POST /api/jobs/{job}/evals/{id}/audits/{aid}/findings/{fid}/decide` — a person accepts or dismisses one finding (job_designer). */
	decideEvalFinding(
		id: string,
		auditId: string,
		findingId: string,
		input: { decision: 'accepted' | 'dismissed'; note?: string },
	): Promise<{ finding: EvalFinding }>;
};

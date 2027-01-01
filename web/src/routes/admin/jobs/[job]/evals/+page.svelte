<script lang="ts">
	// J-Eval: the evaluation platform (0315/0316) — versioned eval instruments per job: cases (the answer key is
	// write-only: only `expected_present` is shown), metrics and graders, the locked train/test split, frozen
	// versions with a recomputed digest, runs with a derived report (mean, CI, noise floor, per-tag, cost, perf),
	// human scores for `pending_label` results, sign-offs (a person approves at the digest), climbs, audits with
	// findings a person decides, and the JSONL export (answer key never exported).
	import '$lib/phone-stack.css';
	import { onMount } from 'svelte';
	import { api } from '$lib/app.svelte';
	import { toast } from '$lib/ui/toaster.svelte';
	import { session } from '$lib/auth/session.svelte';
	import { canWrite as canWriteFor } from '$lib/auth/roles';
	import { fmt } from '$lib/format';
	import { ApiError } from '$lib/api/errors';
	import PageHead from '$lib/ui/PageHead.svelte';
	import Card from '$lib/ui/Card.svelte';
	import Chip from '$lib/ui/Chip.svelte';
	import {
		EVAL_GRADER_KINDS,
		EVAL_RECORD_GATES,
		EVAL_SIGNAL_GATES,
		EVAL_SUBJECT_KINDS,
		EVAL_WIRED_SUBJECTS,
		type EvalAudit,
		type EvalAuditDetail,
		type EvalCase,
		type EvalClimb,
		type EvalClimbDetail,
		type EvalGraderKind,
		type EvalInstrument,
		type EvalMetric,
		type EvalResultRow,
		type EvalRun,
		type EvalRunDetail,
		type EvalSignoff,
		type EvalSubjectKind,
		type EvalVersion,
	} from '$lib/api/types/eval';

	const canWrite = $derived(canWriteFor(session, 'job_designer'));
	const isAdmin = $derived(canWriteFor(session, 'tenant_admin'));
	const GATES: string[] = [...EVAL_SIGNAL_GATES, ...EVAL_RECORD_GATES, 'eval_climb_plan', 'eval_climb_round'];

	let instruments = $state<EvalInstrument[]>([]);
	let selectedId = $state<string | null>(null);
	const selected = $derived(instruments.find((i) => i.id === selectedId) ?? null);
	let cases = $state<EvalCase[]>([]);
	let metrics = $state<EvalMetric[]>([]);
	const humanMetrics = $derived(metrics.filter((m) => m.grader_kind === 'human'));
	let versions = $state<EvalVersion[]>([]);
	let runs = $state<EvalRun[]>([]);
	let signoffs = $state<EvalSignoff[]>([]);
	let climbs = $state<EvalClimb[]>([]);
	let audits = $state<EvalAudit[]>([]);
	let runDetail = $state<EvalRunDetail | null>(null);
	let runResults = $state<{ items: EvalResultRow[]; held_out_hidden: number } | null>(null);
	let selectedRunId = $state<string | null>(null);
	let climbDetail = $state<EvalClimbDetail | null>(null);
	let auditDetail = $state<EvalAuditDetail | null>(null);
	let busy = $state(false);

	// ── forms ──────────────────────────────────────────────────────────────────────────────────────
	let instName = $state('');
	let instKind = $state<EvalSubjectKind>('scripted');
	let instModel = $state('');
	let instEntry = $state('');
	let instPurpose = $state('');
	let caseInput = $state('{"message": "Where is my order?", "subject_output": "It is on the way."}');
	let caseExpected = $state('');
	let caseTags = $state('solo');
	let metricKey = $state('');
	let metricRole = $state<'quality' | 'perf'>('quality');
	let metricKind = $state<'binary' | 'judge' | 'float'>('binary');
	let metricLabel = $state('');
	let metricGraderKind = $state<EvalGraderKind>('deterministic');
	let metricGrader = $state('{"check": "exact"}');
	let metricRubric = $state('');
	let splitSeed = $state('eval-seed');
	let versionNote = $state('');
	let runVariant = $state('baseline');
	let runReps = $state(1);
	let runVersionId = $state('');
	let signoffGate = $state<string>('eval_inputs');
	let signoffNote = $state('');
	let climbTarget = $state('');
	let climbDirection = $state<'higher' | 'lower'>('higher');
	let climbDelta = $state(0.1);
	let climbReps = $state(1);
	let climbStopping = $state<'plateau' | 'rounds' | 'manual'>('plateau');
	let climbChange = $state('');
	let climbA = $state('');
	let climbB = $state('');
	let humanScores = $state<Record<string, string>>({});
	let findingNote = $state('');

	function fail(e: unknown) {
		const msg =
			e instanceof ApiError ? `${e.code}: ${e.message}` : e instanceof Error ? e.message : String(e);
		toast(msg, 'err');
	}

	function parseJson(text: string, what: string): unknown {
		const raw = text.trim();
		if (!raw) throw new Error(`${what} is empty`);
		try {
			return JSON.parse(raw);
		} catch {
			// A bare word is accepted as a JSON string (an answer key or tags are often plain text).
			return raw;
		}
	}

	function tone(status: string): 'ok' | 'warn' | 'err' | 'muted' {
		if (['complete', 'approved', 'ok', 'pass', 'pending_label', 'accepted'].includes(status)) return 'ok';
		if (['partial', 'pending', 'warn', 'truncated', 'running', 'queued', 'open'].includes(status))
			return 'warn';
		if (['void', 'cancelled', 'rejected', 'fail', 'dismissed'].includes(status)) return 'err';
		return 'muted';
	}

	async function loadInstruments() {
		try {
			instruments = (await api().evalInstruments()).items;
			if (selectedId && !instruments.some((i) => i.id === selectedId)) selectedId = null;
		} catch (e) {
			fail(e);
		}
	}

	async function loadSelected() {
		const id = selectedId;
		if (!id) {
			cases = [];
			metrics = [];
			versions = [];
			runs = [];
			signoffs = [];
			climbs = [];
			audits = [];
			runDetail = null;
			runResults = null;
			climbDetail = null;
			auditDetail = null;
			return;
		}
		try {
			const [c, m, v, r, s, cl, a] = await Promise.all([
				api().evalCases(id),
				api().evalMetrics(id),
				api().evalVersions(id),
				api().evalInstrumentRuns(id),
				api().evalSignoffs(id),
				api().evalClimbs(id),
				api().evalAudits(id),
			]);
			cases = c.items;
			metrics = m.items;
			versions = v.items;
			runs = r.items;
			signoffs = s.items;
			climbs = cl.items;
			audits = a.items;
		} catch (e) {
			fail(e);
		}
	}

	async function reload() {
		await loadInstruments();
		await loadSelected();
	}

	$effect(() => {
		void selectedId;
		void loadSelected();
	});

	onMount(() => {
		void loadInstruments();
	});

	async function act(ok: string, fn: () => Promise<unknown>) {
		busy = true;
		try {
			await fn();
			toast(ok);
			await reload();
		} catch (e) {
			fail(e);
		} finally {
			busy = false;
		}
	}

	async function createInstrument() {
		await act('Eval instrument created.', async () => {
			const row = await api().createEvalInstrument({
				name: instName,
				purpose: instPurpose,
				subject_kind: instKind,
				model_ref: instModel,
				entry_point: instEntry,
			});
			selectedId = row.id;
			instName = '';
		});
	}

	async function addCase() {
		const id = selectedId;
		if (!id) return;
		await act('Case added.', async () => {
			const input = parseJson(caseInput, 'Case input');
			if (!input || typeof input !== 'object' || Array.isArray(input))
				throw new Error('Case input must be a JSON object');
			const tags = caseTags
				.split(',')
				.map((t) => t.trim())
				.filter(Boolean);
			await api().createEvalCase(id, {
				input: input as Record<string, unknown>,
				...(caseExpected.trim() ? { expected: parseJson(caseExpected, 'Expected') } : {}),
				tags,
			});
			caseExpected = '';
		});
	}

	async function removeCase(caseId: string) {
		if (!selectedId) return;
		await act('Case deleted.', () => api().deleteEvalCase(selectedId!, caseId));
	}

	async function addMetric() {
		const id = selectedId;
		if (!id) return;
		await act('Metric added.', async () => {
			const grader = parseJson(metricGrader, 'Grader');
			if (!grader || typeof grader !== 'object' || Array.isArray(grader))
				throw new Error('Grader must be a JSON object');
			await api().createEvalMetric(id, {
				key: metricKey,
				role: metricRole,
				kind: metricKind,
				label: metricLabel,
				grader_kind: metricGraderKind,
				grader: grader as Record<string, unknown>,
				...(metricRubric.trim() ? { rubric: metricRubric } : {}),
			});
			metricKey = '';
			metricLabel = '';
			metricRubric = '';
		});
	}

	async function removeMetric(key: string) {
		if (!selectedId) return;
		await act('Metric deleted.', () => api().deleteEvalMetric(selectedId!, key));
	}

	async function drawSplit() {
		if (!selectedId) return;
		await act('Split drawn and locked.', () =>
			api().drawEvalSplit(selectedId!, { seed: splitSeed || undefined }),
		);
	}

	async function createVersion() {
		if (!selectedId) return;
		await act('Version frozen.', () =>
			api().createEvalVersion(selectedId!, versionNote.trim() ? { note: versionNote } : {}),
		);
	}

	async function startRun() {
		if (!selectedId) return;
		await act('Run finished.', async () => {
			const run = await api().startEvalRun(selectedId!, {
				variant: runVariant || undefined,
				reps: runReps,
				version_id: runVersionId || undefined,
			});
			selectedRunId = run.id;
			await showRun(run.id);
		});
	}

	async function showRun(runId: string) {
		const id = selectedId;
		if (!id) return;
		selectedRunId = runId;
		try {
			const [detail, results] = await Promise.all([
				api().evalInstrumentRun(id, runId),
				api().evalRunResults(id, runId),
			]);
			runDetail = detail;
			runResults = { items: results.items, held_out_hidden: results.held_out_hidden };
		} catch (e) {
			fail(e);
		}
	}

	async function regrade(runId: string) {
		if (!selectedId) return;
		await act('Regraded from stored traces.', async () => {
			const r = await api().regradeEvalRun(selectedId!, runId, {});
			selectedRunId = r.run.id;
			await showRun(r.run.id);
		});
	}

	async function exportRun(runId: string) {
		if (!selectedId) return;
		try {
			const f = await api().exportEvalRun(selectedId, runId);
			const href = URL.createObjectURL(
				new Blob([f.body], { type: f.content_type || 'application/x-ndjson' }),
			);
			const a = document.createElement('a');
			a.href = href;
			a.download = f.filename || `eval-run-${runId}.jsonl`;
			a.click();
			setTimeout(() => URL.revokeObjectURL(href), 0);
			toast(`Exported ${a.download}.`);
		} catch (e) {
			fail(e);
		}
	}

	// `metric` is named only when the instrument has more than one human metric.
	async function scoreHuman(row: EvalResultRow, metric?: string) {
		const id = selectedId;
		if (!id || !selectedRunId) return;
		const key = `${row.case_id}:${row.rep}${metric ? `:${metric}` : ''}`;
		const raw = humanScores[key];
		const score = Number(raw);
		// a cleared number input binds null, which Number() would read as a score of 0
		if (raw == null || raw === '' || !Number.isFinite(score) || score < 0 || score > 1) {
			toast('Enter a score between 0 and 1.', 'err');
			return;
		}
		await act('Human score saved.', async () => {
			await api().setEvalHumanScore(id, selectedRunId!, row.case_id, row.rep, {
				score,
				...(metric ? { metric } : {}),
			});
			await showRun(selectedRunId!);
		});
	}

	async function requestSignoff() {
		if (!selectedId) return;
		await act('Sign-off requested.', () =>
			api().requestEvalSignoff(selectedId!, {
				gate: signoffGate,
				...(signoffNote.trim() ? { note: signoffNote } : {}),
			}),
		);
	}

	async function decideSignoff(signoffId: string, decision: 'approve' | 'reject') {
		if (!selectedId) return;
		await act(`Sign-off ${decision === 'approve' ? 'approved' : 'rejected'}.`, () =>
			api().decideEvalSignoff(selectedId!, signoffId, { decision }),
		);
	}

	async function createClimb() {
		if (!selectedId) return;
		await act('Climb created.', async () => {
			const climb = await api().createEvalClimb(selectedId!, {
				goal: { target: climbTarget, direction: climbDirection, hold: [] },
				delta: climbDelta,
				reps: climbReps,
				stopping: climbStopping,
				...(climbStopping === 'rounds' ? { rounds: 3 } : {}),
			});
			await showClimb(climb.id);
		});
	}

	async function showClimb(climbId: string) {
		if (!selectedId) return;
		try {
			climbDetail = await api().evalClimb(selectedId, climbId);
		} catch (e) {
			fail(e);
		}
	}

	async function climbRound(climbId: string, round?: number) {
		if (!selectedId) return;
		await act(round ? 'Round resumed.' : 'Round created.', async () => {
			await api().evalClimbRound(
				selectedId!,
				climbId,
				round ? { round } : { change_md: climbChange, target: climbTarget || undefined },
			);
			climbChange = '';
			await showClimb(climbId);
		});
	}

	async function climbStop(climbId: string) {
		if (!selectedId) return;
		await act('Climb stopped.', async () => {
			await api().evalClimbStop(selectedId!, climbId);
			await showClimb(climbId);
		});
	}

	async function climbCompare(climbId: string) {
		if (!selectedId) return;
		await act('Runs compared.', async () => {
			const r = await api().evalClimbCompare(selectedId!, climbId, {
				a_run_id: climbA,
				b_run_id: climbB,
			});
			toast(`comparable=${String(r.comparable)}`);
			await showClimb(climbId);
		});
	}

	async function runAudit() {
		if (!selectedId) return;
		await act('Audit recorded.', async () => {
			const r = await api().startEvalAudit(selectedId!, {});
			auditDetail = r;
			await reload();
		});
	}

	async function showAudit(auditId: string) {
		if (!selectedId) return;
		try {
			auditDetail = await api().evalAudit(selectedId, auditId);
		} catch (e) {
			fail(e);
		}
	}

	async function decideFinding(findingId: string, decision: 'accepted' | 'dismissed') {
		const id = selectedId;
		const auditId = auditDetail?.audit.id;
		if (!id || !auditId) return;
		await act(`Finding ${decision}.`, async () => {
			await api().decideEvalFinding(id, auditId, findingId, {
				decision,
				...(findingNote.trim() ? { note: findingNote } : {}),
			});
			findingNote = '';
			await showAudit(auditId);
			await reload();
		});
	}
</script>

<PageHead
	title="Evaluations"
	sub="Versioned eval instruments per job: cases, graders, the locked split, frozen versions, runs and their reports, human scores, sign-offs, climbs and audits."
>
	{#snippet actions()}
		<button class="btn sm" type="button" onclick={() => reload()} disabled={busy}>Refresh</button>
	{/snippet}
</PageHead>

<Card title="Instruments" sub="One eval = one instrument, scoped to this job.">
	{#if instruments.length === 0}
		<p class="muted">No eval instruments yet.</p>
	{:else}
		<div class="tbl-wrap">
			<table class="tbl">
				<thead>
					<tr>
						<th>Name</th>
						<th>Subject</th>
						<th>Model</th>
						<th>Split</th>
						<th>Status</th>
					</tr>
				</thead>
				<tbody>
					{#each instruments as inst (inst.id)}
						<tr>
							<td>
								<button
									class="btn sm"
									type="button"
									onclick={() => {
										selectedId = inst.id;
										runDetail = null;
										runResults = null;
										selectedRunId = null;
										climbDetail = null;
										auditDetail = null;
									}}
								>
									{inst.name}
								</button>
							</td>
							<td>
								<Chip
									text={inst.subject_kind}
									variant={EVAL_WIRED_SUBJECTS.includes(inst.subject_kind) ? 'ok' : 'warn'}
									title={EVAL_WIRED_SUBJECTS.includes(inst.subject_kind)
										? 'wired subject kind'
										: 'declared, refused at run start (422 subject_not_wired)'}
								/>
							</td>
							<td class="mono">{inst.model_ref || '—'}</td>
							<td>
								{inst.split_sha256 ? `locked ${inst.split_sha256.slice(0, 10)}…` : 'not drawn'}
							</td>
							<td><Chip text={inst.status} variant={tone(inst.status)} /></td>
						</tr>
					{/each}
				</tbody>
			</table>
		</div>
	{/if}
	{#if canWrite}
		<div class="form-grid">
			<label class="field">
				<span class="label">Name</span>
				<input class="input" bind:value={instName} placeholder="website help eval" />
			</label>
			<label class="field">
				<span class="label">Subject kind</span>
				<select class="input" bind:value={instKind}>
					{#each EVAL_SUBJECT_KINDS as k (k)}
						<option value={k}>{k}{EVAL_WIRED_SUBJECTS.includes(k) ? '' : ' (not wired)'}</option>
					{/each}
				</select>
			</label>
			<label class="field">
				<span class="label">Model ref</span>
				<input class="input" bind:value={instModel} placeholder="subject-m1" />
			</label>
			<label class="field">
				<span class="label">Entry point</span>
				<input class="input" bind:value={instEntry} placeholder="P1 / draft / —" />
			</label>
			<label class="field">
				<span class="label">Purpose</span>
				<input class="input" bind:value={instPurpose} placeholder="what this eval decides" />
			</label>
		</div>
		<div class="actions">
			<button
				class="btn primary sm"
				type="button"
				disabled={busy || !instName.trim()}
				onclick={createInstrument}
			>
				Create instrument
			</button>
		</div>
	{/if}
</Card>

{#if selected}
	<Card title={selected.name} sub={`${selected.subject_kind} · ${selected.id}`}>
		<div class="kvs">
			<span class="label">Digest</span>
			<span class="mono">{selected.current_version_id ? 'see versions' : 'no version yet'}</span>
			<span class="label">Split</span>
			<span class="mono">{selected.split_sha256 ?? 'not drawn'}</span>
		</div>
	</Card>

	<Card title="Cases" sub="The answer key is write-only: saved with the case, never returned.">
		{#if cases.length === 0}
			<p class="muted">No cases yet.</p>
		{:else}
			<div class="tbl-wrap">
				<table class="tbl">
					<thead>
						<tr>
							<th>#</th>
							<th>Input</th>
							<th>Tags</th>
							<th>Split</th>
							<th>Expected</th>
							<th></th>
						</tr>
					</thead>
					<tbody>
						{#each cases as c (c.id)}
							<tr>
								<td>{c.ordinal}</td>
								<td class="mono">{JSON.stringify(c.input)}</td>
								<td>{c.tags.join(', ') || '—'}</td>
								<td><Chip text={c.split} variant={tone(c.split)} /></td>
								<td>{c.expected_present ? 'written (hidden)' : '—'}</td>
								<td>
									{#if canWrite}
										<button class="btn sm" type="button" onclick={() => removeCase(c.id)}>Delete</button>
									{/if}
								</td>
							</tr>
						{/each}
					</tbody>
				</table>
			</div>
		{/if}
		{#if canWrite}
			<div class="form-grid">
				<label class="field">
					<span class="label">Input (JSON object)</span>
					<textarea class="input mono" rows="3" bind:value={caseInput}></textarea>
				</label>
				<label class="field">
					<span class="label">Expected (answer key, write-only)</span>
					<textarea class="input mono" rows="3" bind:value={caseExpected}></textarea>
				</label>
				<label class="field">
					<span class="label">Tags (comma separated; first = stratum)</span>
					<input class="input" bind:value={caseTags} />
				</label>
			</div>
			<div class="actions">
				<button class="btn primary sm" type="button" disabled={busy} onclick={addCase}>Add case</button>
			</div>
		{/if}
	</Card>

	<Card
		title="Metrics and graders"
		sub="Quality metrics are graded; perf metrics (grader none) are measured from the slot."
	>
		{#if metrics.length === 0}
			<p class="muted">No metrics yet.</p>
		{:else}
			<div class="tbl-wrap">
				<table class="tbl">
					<thead>
						<tr>
							<th>Key</th>
							<th>Role</th>
							<th>Kind</th>
							<th>Grader</th>
							<th>Label</th>
							<th>Grader config</th>
							<th></th>
						</tr>
					</thead>
					<tbody>
						{#each metrics as m (m.key)}
							<tr>
								<td class="mono">{m.key}</td>
								<td>{m.role}</td>
								<td>{m.kind}</td>
								<td><Chip text={m.grader_kind} variant={tone(m.grader_kind)} /></td>
								<td>
									{m.label}
									{#if m.rubric}<div class="cell-sub">{m.rubric}</div>{/if}
								</td>
								<td class="mono">{JSON.stringify(m.grader)}</td>
								<td>
									{#if canWrite}
										<button class="btn sm" type="button" onclick={() => removeMetric(m.key)}>Delete</button>
									{/if}
								</td>
							</tr>
						{/each}
					</tbody>
				</table>
			</div>
		{/if}
		{#if canWrite}
			<div class="form-grid">
				<label class="field">
					<span class="label">Key</span>
					<input class="input mono" bind:value={metricKey} placeholder="answer_exact" />
				</label>
				<label class="field">
					<span class="label">Role</span>
					<select class="input" bind:value={metricRole}>
						<option value="quality">quality</option>
						<option value="perf">perf</option>
					</select>
				</label>
				<label class="field">
					<span class="label">Kind</span>
					<select class="input" bind:value={metricKind}>
						<option value="binary">binary</option>
						<option value="judge">judge</option>
						<option value="float">float</option>
					</select>
				</label>
				<label class="field">
					<span class="label">Grader kind</span>
					<select class="input" bind:value={metricGraderKind}>
						{#each EVAL_GRADER_KINDS as g (g)}
							<option value={g}>{g}</option>
						{/each}
					</select>
				</label>
				<label class="field">
					<span class="label">Label</span>
					<input class="input" bind:value={metricLabel} placeholder="Answer accuracy" />
				</label>
				<label class="field">
					<span class="label">Rubric (rubric/pairwise)</span>
					<input class="input" bind:value={metricRubric} />
				</label>
				<label class="field">
					<span class="label">Grader JSON</span>
					<input class="input mono" bind:value={metricGrader} />
				</label>
			</div>
			<div class="actions">
				<button class="btn primary sm" type="button" disabled={busy || !metricKey.trim()} onclick={addMetric}>
					Add metric
				</button>
			</div>
		{/if}
	</Card>

	<Card
		title="Split and versions"
		sub="The split is drawn once and locked; a version freezes the current rows under a recomputed digest."
	>
		{#if canWrite}
			<div class="form-grid">
				<label class="field">
					<span class="label">Split seed</span>
					<input class="input" bind:value={splitSeed} />
				</label>
				<label class="field">
					<span class="label">Version note</span>
					<input class="input" bind:value={versionNote} placeholder="first frozen instrument" />
				</label>
			</div>
			<div class="actions">
				<button class="btn sm" type="button" disabled={busy || !!selected.split_sha256} onclick={drawSplit}>
					Draw split
				</button>
				<button class="btn primary sm" type="button" disabled={busy} onclick={createVersion}>
					Freeze version
				</button>
			</div>
		{/if}
		{#if versions.length > 0}
			<div class="tbl-wrap">
				<table class="tbl">
					<thead>
						<tr>
							<th>#</th>
							<th>Digest</th>
							<th>Split</th>
							<th>Note</th>
							<th>Created</th>
						</tr>
					</thead>
					<tbody>
						{#each versions as v (v.id)}
							<tr>
								<td>v{v.ordinal}</td>
								<td class="mono">{v.digest.slice(0, 24)}…</td>
								<td class="mono">{v.split_sha256 ? v.split_sha256.slice(0, 10) : '—'}</td>
								<td>{v.note || '—'}</td>
								<td>{new Date(v.created_at).toLocaleString()}</td>
							</tr>
						{/each}
					</tbody>
				</table>
			</div>
		{/if}
	</Card>

	<Card title="Runs" sub="Start (or resume) a run; the report is derived from the rows on every read.">
		{#if canWrite}
			<div class="form-grid">
				<label class="field">
					<span class="label">Variant</span>
					<input class="input" bind:value={runVariant} placeholder="baseline or v1" />
				</label>
				<label class="field">
					<span class="label">Reps</span>
					<input class="input" type="number" min="1" max="20" bind:value={runReps} />
				</label>
				<label class="field">
					<span class="label">Version</span>
					<select class="input" bind:value={runVersionId}>
						<option value="">current version</option>
						{#each versions as v (v.id)}
							<option value={v.id}>v{v.ordinal} · {v.digest.slice(0, 12)}</option>
						{/each}
					</select>
				</label>
			</div>
			<div class="actions">
				<button class="btn primary sm" type="button" disabled={busy} onclick={startRun}>Start run</button>
			</div>
		{/if}
		{#if runs.length > 0}
			<div class="tbl-wrap">
				<table class="tbl">
					<thead>
						<tr>
							<th>Variant</th>
							<th>Status</th>
							<th>Reps</th>
							<th>Cases</th>
							<th>Created</th>
							<th></th>
						</tr>
					</thead>
					<tbody>
						{#each runs as r (r.id)}
							<tr>
								<td class="mono">{r.variant}</td>
								<td><Chip text={r.status} variant={tone(r.status)} /></td>
								<td>{r.reps}</td>
								<td>{r.case_count}</td>
								<td>{new Date(r.created_at).toLocaleString()}</td>
								<td>
									<button class="btn sm" type="button" onclick={() => showRun(r.id)}>Report</button>
									{#if canWrite}
										<button class="btn sm" type="button" onclick={() => regrade(r.id)}>Regrade</button>
									{/if}
									<button class="btn sm" type="button" onclick={() => exportRun(r.id)}>Export</button>
								</td>
							</tr>
						{/each}
					</tbody>
				</table>
			</div>
		{/if}

		{#if runDetail}
			{@const rep = runDetail.report}
			<div class="kpis">
				<div class="kpi">
					<span class="label">Graded</span>
					<strong>{rep.graded} / {rep.cases}</strong>
				</div>
				<div class="kpi">
					<span class="label">Truncated</span>
					<strong>{rep.truncated}</strong>
				</div>
				<div class="kpi">
					<span class="label">Pending label</span>
					<strong>{rep.pending_label}</strong>
				</div>
				<div class="kpi">
					<span class="label">Noise floor</span>
					<strong>{rep.noise_floor == null ? '—' : rep.noise_floor.toFixed(4)}</strong>
				</div>
				<div class="kpi">
					<span class="label">Cost ({rep.cost.unit})</span>
					<strong>{rep.cost.total.toFixed(3)}</strong>
					{#if rep.cost.unpriced > 0}
						<div class="kpi-foot">{rep.cost.unpriced} unpriced row(s)</div>
					{/if}
				</div>
			</div>

			<div class="tbl-wrap">
				<table class="tbl">
					<thead>
						<tr>
							<th>Metric</th>
							<th>Role</th>
							<th>n</th>
							<th>Mean</th>
							<th>95% CI</th>
							<th>Headroom</th>
						</tr>
					</thead>
					<tbody>
						{#each [...rep.metrics, ...rep.perf] as m (m.key)}
							<tr>
								<td>
									{m.label} <span class="mono cell-sub">{m.key}</span>
								</td>
								<td>{m.role}</td>
								<td>{m.n}</td>
								<td>
									{m.mean == null
										? '—'
										: m.kind === 'binary'
											? fmt.pct(m.mean)
											: fmt.n(Number(m.mean.toFixed(3)))}
								</td>
								<td>
									{m.ci_low == null || m.ci_high == null
										? '—'
										: `[${Number(m.ci_low.toFixed(3))}, ${Number(m.ci_high.toFixed(3))}]`}
								</td>
								<td>{m.role === 'quality' ? (rep.headroom == null ? '—' : fmt.pct(rep.headroom)) : '—'}</td>
							</tr>
						{/each}
					</tbody>
				</table>
			</div>

			{#if rep.errors.total > 0}
				<h3>Failed attempts ({rep.errors.total})</h3>
				<div class="tbl-wrap">
					<table class="tbl">
						<thead>
							<tr>
								<th>Case</th>
								<th>Rep</th>
								<th>Attempt</th>
								<th>Class</th>
								<th>Message</th>
							</tr>
						</thead>
						<tbody>
							{#each runDetail.attempts as a (a.id)}
								<tr>
									<td class="mono">{a.case_id.slice(0, 8)}</td>
									<td>{a.rep}</td>
									<td>{a.attempt}</td>
									<td><Chip text={a.failure_class} variant="err" /></td>
									<td>{a.message}</td>
								</tr>
							{/each}
						</tbody>
					</table>
				</div>
			{/if}

			{#if runResults}
				<h3>Results</h3>
				{#if runResults.held_out_hidden > 0}
					<p class="muted">
						{runResults.held_out_hidden} held-out (test-split) row(s) are hidden from your role.
					</p>
				{/if}
				<div class="tbl-wrap">
					<table class="tbl">
						<thead>
							<tr>
								<th>Case</th>
								<th>Rep</th>
								<th>Split</th>
								<th>Status</th>
								<th>Grade</th>
								<th>Latency</th>
								<th>Human score</th>
							</tr>
						</thead>
						<tbody>
							{#each runResults.items as row (`${row.case_id}:${row.rep}`)}
								<tr>
									<td class="mono">{row.case_id.slice(0, 8)}</td>
									<td>{row.rep}</td>
									<td>{row.split}</td>
									<td><Chip text={row.status} variant={tone(row.status)} /></td>
									<td class="mono">{JSON.stringify(row.grade)}</td>
									<td>{fmt.ms(row.latency_ms)}</td>
									<td>
										{#if humanMetrics.length > 1}
											{#each humanMetrics as m (m.key)}
												<div>
													<span class="label">{m.label}</span>
													{#if row.grade[m.key] != null}
														{row.grade[m.key]}
													{:else if row.status === 'pending_label'}
														<Chip text="open" variant="warn" />
														{#if canWrite}
															<input
																class="input"
																type="number"
																min="0"
																max="1"
																step="0.05"
																placeholder="0..1"
																aria-label={`${m.label} score`}
																bind:value={humanScores[`${row.case_id}:${row.rep}:${m.key}`]}
															/>
															<button
																class="btn sm"
																type="button"
																disabled={busy}
																onclick={() => scoreHuman(row, m.key)}
															>
																Score
															</button>
														{/if}
													{:else}
														—
													{/if}
												</div>
											{/each}
										{:else if row.status === 'pending_label' && canWrite}
											<input
												class="input"
												type="number"
												min="0"
												max="1"
												step="0.05"
												placeholder="0..1"
												bind:value={humanScores[`${row.case_id}:${row.rep}`]}
											/>
											<button class="btn sm" type="button" disabled={busy} onclick={() => scoreHuman(row)}>
												Score
											</button>
										{:else if row.human_score != null}
											{row.human_score}
										{:else}
											—
										{/if}
									</td>
								</tr>
							{/each}
						</tbody>
					</table>
				</div>
			{/if}
		{/if}
	</Card>

	<Card
		title="Sign-offs"
		sub="A sign-off is bound to the digest recomputed from the rows; only a tenant admin (person) decides."
	>
		{#if canWrite}
			<div class="form-grid">
				<label class="field">
					<span class="label">Gate</span>
					<select class="input" bind:value={signoffGate}>
						{#each GATES as g (g)}
							<option value={g}>{g}</option>
						{/each}
					</select>
				</label>
				<label class="field">
					<span class="label">Note</span>
					<input class="input" bind:value={signoffNote} />
				</label>
			</div>
			<div class="actions">
				<button class="btn primary sm" type="button" disabled={busy} onclick={requestSignoff}>
					Request sign-off
				</button>
			</div>
		{/if}
		{#if signoffs.length > 0}
			<div class="tbl-wrap">
				<table class="tbl">
					<thead>
						<tr>
							<th>Gate</th>
							<th>Status</th>
							<th>Artifact</th>
							<th>Requested</th>
							<th>Decided</th>
							<th></th>
						</tr>
					</thead>
					<tbody>
						{#each signoffs as s (s.id)}
							<tr>
								<td>{s.gate}</td>
								<td><Chip text={s.status} variant={tone(s.status)} /></td>
								<td class="mono">{s.artifact_sha256.slice(0, 16)}…</td>
								<td>{s.requested_by}</td>
								<td>{s.decided_by ?? '—'}</td>
								<td>
									{#if s.status === 'pending' && isAdmin}
										<button
											class="btn sm"
											type="button"
											disabled={busy}
											onclick={() => decideSignoff(s.id, 'approve')}
										>
											Approve
										</button>
										<button
											class="btn sm"
											type="button"
											disabled={busy}
											onclick={() => decideSignoff(s.id, 'reject')}
										>
											Reject
										</button>
									{/if}
								</td>
							</tr>
						{/each}
					</tbody>
				</table>
			</div>
		{/if}
	</Card>

	<Card
		title="Climbs"
		sub="Guarded hillclimb over held-out cases: plan sign-off, per-round change, comparison, narrative, no automatic promotion."
	>
		{#if canWrite}
			<div class="form-grid">
				<label class="field">
					<span class="label">Target metric</span>
					<input class="input mono" bind:value={climbTarget} placeholder="answer_exact" />
				</label>
				<label class="field">
					<span class="label">Direction</span>
					<select class="input" bind:value={climbDirection}>
						<option value="higher">higher</option>
						<option value="lower">lower</option>
					</select>
				</label>
				<label class="field">
					<span class="label">Delta</span>
					<input class="input" type="number" step="0.01" bind:value={climbDelta} />
				</label>
				<label class="field">
					<span class="label">Reps</span>
					<input class="input" type="number" min="1" bind:value={climbReps} />
				</label>
				<label class="field">
					<span class="label">Stopping</span>
					<select class="input" bind:value={climbStopping}>
						<option value="plateau">plateau</option>
						<option value="rounds">rounds</option>
						<option value="manual">manual</option>
					</select>
				</label>
			</div>
			<div class="actions">
				<button
					class="btn primary sm"
					type="button"
					disabled={busy || !climbTarget.trim()}
					onclick={createClimb}
				>
					Create climb
				</button>
			</div>
		{/if}
		{#if climbs.length > 0}
			<div class="tbl-wrap">
				<table class="tbl">
					<thead>
						<tr>
							<th>Goal</th>
							<th>Status</th>
							<th>Round</th>
							<th>Best</th>
							<th></th>
						</tr>
					</thead>
					<tbody>
						{#each climbs as c (c.id)}
							<tr>
								<td class="mono">{JSON.stringify(c.goal)}</td>
								<td><Chip text={c.status} variant={tone(c.status)} /></td>
								<td>{c.current_round}</td>
								<td>
									{c.best_round ?? '—'}
									{c.best_test_score == null ? '' : `(${c.best_test_score.toFixed(3)})`}
								</td>
								<td><button class="btn sm" type="button" onclick={() => showClimb(c.id)}>Open</button></td>
							</tr>
						{/each}
					</tbody>
				</table>
			</div>
		{/if}
		{#if climbDetail}
			<h3>Climb {climbDetail.id.slice(0, 8)}</h3>
			{#if climbDetail.narrative_md}
				<p class="note">{climbDetail.narrative_md}</p>
			{/if}
			{#if climbDetail.rounds.length > 0}
				<div class="tbl-wrap">
					<table class="tbl">
						<thead>
							<tr>
								<th>Round</th>
								<th>Variant</th>
								<th>Status</th>
								<th>Change</th>
								<th></th>
							</tr>
						</thead>
						<tbody>
							{#each climbDetail.rounds as r (r.round)}
								<tr>
									<td>{r.round}</td>
									<td class="mono">{r.variant}</td>
									<td><Chip text={r.status} variant={tone(r.status)} /></td>
									<td>{r.change_md || '—'}</td>
									<td>
										{#if canWrite && ['queued', 'running', 'partial'].includes(r.status)}
											<button
												class="btn sm"
												type="button"
												disabled={busy}
												onclick={() => climbRound(climbDetail!.id, r.round)}
											>
												Resume
											</button>
										{/if}
									</td>
								</tr>
							{/each}
						</tbody>
					</table>
				</div>
			{/if}
			{#if canWrite}
				<div class="form-grid">
					<label class="field">
						<span class="label">Next round change</span>
						<input class="input" bind:value={climbChange} placeholder="what changes in this round" />
					</label>
					<label class="field">
						<span class="label">Compare A run id</span>
						<input class="input mono" bind:value={climbA} />
					</label>
					<label class="field">
						<span class="label">Compare B run id</span>
						<input class="input mono" bind:value={climbB} />
					</label>
				</div>
				<div class="actions">
					<button class="btn sm" type="button" disabled={busy} onclick={() => climbRound(climbDetail!.id)}>
						Propose round
					</button>
					<button
						class="btn sm"
						type="button"
						disabled={busy || !climbA || !climbB}
						onclick={() => climbCompare(climbDetail!.id)}
					>
						Compare runs
					</button>
					<button class="btn sm" type="button" disabled={busy} onclick={() => climbStop(climbDetail!.id)}>
						Stop climb
					</button>
				</div>
			{/if}
		{/if}
	</Card>

	<Card
		title="Audits"
		sub="The mechanical checklist and grader controls (oracle / null / judge guard) recorded against a version; a person decides each finding."
	>
		{#if canWrite}
			<div class="actions">
				<button class="btn primary sm" type="button" disabled={busy} onclick={runAudit}>Run audit</button>
			</div>
		{/if}
		{#if audits.length > 0}
			<div class="tbl-wrap">
				<table class="tbl">
					<thead>
						<tr>
							<th>When</th>
							<th>Digest</th>
							<th>Controls</th>
							<th>Checklist</th>
							<th></th>
						</tr>
					</thead>
					<tbody>
						{#each audits as a (a.id)}
							<tr>
								<td>{new Date(a.created_at).toLocaleString()}</td>
								<td class="mono">{a.instrument_digest.slice(0, 16)}…</td>
								<td>
									<Chip
										text={a.summary.controls_pass ? 'pass' : 'fail'}
										variant={a.summary.controls_pass ? 'ok' : 'err'}
									/>
								</td>
								<td>
									<Chip
										text={a.summary.checklist_pass ? 'pass' : 'fail'}
										variant={a.summary.checklist_pass ? 'ok' : 'warn'}
									/>
								</td>
								<td><button class="btn sm" type="button" onclick={() => showAudit(a.id)}>Open</button></td>
							</tr>
						{/each}
					</tbody>
				</table>
			</div>
		{/if}
		{#if auditDetail}
			<h3>Audit {auditDetail.audit.id.slice(0, 8)}</h3>
			<div class="tbl-wrap">
				<table class="tbl">
					<thead>
						<tr>
							<th>Check</th>
							<th>Status</th>
							<th>Detail</th>
						</tr>
					</thead>
					<tbody>
						{#each auditDetail.audit.checklist as it (it.key)}
							<tr>
								<td class="mono">{it.key}</td>
								<td><Chip text={it.status} variant={tone(it.status)} /></td>
								<td class="mono">{JSON.stringify(it.detail)}</td>
							</tr>
						{/each}
					</tbody>
				</table>
			</div>
			<h4>Controls</h4>
			<pre class="mono">{JSON.stringify(auditDetail.audit.controls, null, 2)}</pre>
			<h4>Findings ({auditDetail.findings.length})</h4>
			{#if auditDetail.findings.length === 0}
				<p class="muted">No findings.</p>
			{:else}
				<div class="tbl-wrap">
					<table class="tbl">
						<thead>
							<tr>
								<th>Code</th>
								<th>Severity</th>
								<th>Message</th>
								<th>Decision</th>
								<th></th>
							</tr>
						</thead>
						<tbody>
							{#each auditDetail.findings as f (f.id)}
								<tr>
									<td class="mono">{f.code}</td>
									<td><Chip text={f.severity} variant={tone(f.severity)} /></td>
									<td>{f.message}</td>
									<td>
										<Chip text={f.decision} variant={tone(f.decision)} />
										{#if f.decision_note}<div class="cell-sub">{f.decision_note}</div>{/if}
									</td>
									<td>
										{#if f.decision === 'open' && canWrite}
											<input class="input" bind:value={findingNote} placeholder="note (optional)" />
											<button
												class="btn sm"
												type="button"
												disabled={busy}
												onclick={() => decideFinding(f.id, 'accepted')}
											>
												Accept
											</button>
											<button
												class="btn sm"
												type="button"
												disabled={busy}
												onclick={() => decideFinding(f.id, 'dismissed')}
											>
												Dismiss
											</button>
										{/if}
									</td>
								</tr>
							{/each}
						</tbody>
					</table>
				</div>
			{/if}
		{/if}
	</Card>
{/if}

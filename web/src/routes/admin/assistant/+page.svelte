<script lang="ts">
	// Job authoring assistant (admin-assistant): the tenant admin describes the business in chat, attaches the
	// documents they already have, answers (or waives) the assistant's doubts, accepts a proposed job configuration
	// (written through the ordinary handler) and asks for read-only portfolio split/combine advice.
	// Reads are open to any tenant member; creating a session, messaging, uploading, answering, accepting and the
	// portfolio analysis need tenant_admin (Accept follows each proposal kind's owning role). Every write goes
	// through the authoring API — the page never calls fetch.
	import { onDestroy, onMount } from 'svelte';
	import { api, guard } from '$lib/app.svelte';
	import { ApiError } from '$lib/api/errors';
	import { session } from '$lib/auth/session.svelte';
	import { canTenantAdmin, canWriteAny, writeAnyHint, writeHint } from '$lib/auth/roles';
	import { ROLE_LABEL, type JobSummary, type Role } from '$lib/api/types/core';
	import { PROVIDERS_LINK, tenantRunHref } from '$lib/journey/B8Generator';
	import { Latest, Resource } from '$lib/load.svelte';
	import { fmtBytes } from '$lib/tenant/retrieval';
	import { errText, when } from '$lib/tenant/ui';
	import { toast } from '$lib/ui/toaster.svelte';
	import type {
		AcceptAuthoringProposalResponse,
		AnswerAuthoringQuestionResponse,
		AuthoringArtifact,
		AuthoringPortfolioResponse,
		AuthoringProposal,
		AuthoringQuestion,
		AuthoringRecommendation,
		AuthoringSession,
		AuthoringSessionsResponse,
		AuthoringCandidate,
		CreateAuthoringSession,
		DraftAuthoringProposalResponse,
		SendAuthoringMessageResponse,
		SessionView,
	} from '$lib/api/types/authoring';
	import PageHead from '$lib/ui/PageHead.svelte';
	import LoadState from '$lib/ui/LoadState.svelte';
	import Card from '$lib/ui/Card.svelte';
	import Chip from '$lib/ui/Chip.svelte';
	import Callout from '$lib/ui/Callout.svelte';
	import Markdown from '$lib/ui/Markdown.svelte';
	import ActionButton from '$lib/ui/ActionButton.svelte';
	import JsonView from '$lib/ui/JsonView.svelte';
	import KeyValues from '$lib/ui/KeyValues.svelte';
	import Icon from '$lib/ui/Icon.svelte';
	import Select from '$lib/ui/Select.svelte';
	import {
		ACCEPT_ANY_ROLES,
		QUEUED_NOTICE,
		acceptRole,
		artifactVariant,
		attachmentNamesOf,
		confidenceText,
		createdJobOf,
		evidencePairs,
		journeyRunOf,
		latestCandidates,
		openCreateJobFor,
		proposalDetail,
		proposalKindLabel,
		proposalTarget,
		proposalVariant,
		questionVariant,
		recommendationJobs,
		recommendationKindLabel,
		recommendationVariant,
		scopeLabel,
		selectionOf,
		sourceVariant,
		suggestionsOf,
		toolCallsOf,
		toolStatusVariant,
		valueText,
		waivedIdsOf,
	} from './authoring-view';

	const SCOPES: ('create' | 'review')[] = ['create', 'review'];

	type UploadChip = {
		key: string;
		name: string;
		state: 'uploading' | 'ready' | 'error';
		artifact?: AuthoringArtifact;
		error?: string;
	};
	type ProposalError = { text: string; providerMissing: boolean };
	type JourneyRun = { jobKey: string; runId: number };

	const sessions = new Resource<AuthoringSessionsResponse>(
		() => api().listAuthoringSessions(),
		() => false,
	);

	// ---- session list + selection
	let selectedId = $state<string | null>(null);
	let view = $state<SessionView | null>(null);
	let viewLoading = $state(false);
	let viewError = $state<string | null>(null);
	const viewLatest = new Latest();

	// ---- create session
	let newTitle = $state('');
	let newScope = $state<'create' | 'review'>('create');
	let creating = $state(false);

	// ---- composer + uploads
	let draft = $state('');
	// per-session in-flight sends: switching sessions neither blocks the new composer nor lets a late response
	// overwrite the session on screen
	let sendingBy = $state<Record<string, boolean>>({});
	const sendingId = $derived(selectedId !== null && sendingBy[selectedId] === true ? selectedId : null);
	const sending = $derived(sendingId !== null);
	// per-session draft attachment chips: switching sessions neither drops a session's uploads nor shows another's
	let chipsBy = $state<Record<string, UploadChip[]>>({});
	const chips = $derived(selectedId !== null ? (chipsBy[selectedId] ?? []) : []);
	let uploadNotice = $state('');
	// per-session in-flight uploads: switching sessions neither blocks the new composer nor loses the count
	let uploadsBy = $state<Record<string, number>>({});
	const uploadsInFlight = $derived(selectedId !== null ? (uploadsBy[selectedId] ?? 0) : 0);
	let picker = $state<HTMLInputElement | null>(null);
	let feedEl = $state<HTMLDivElement | null>(null);
	let lastTurns = 0;

	// ---- questions / proposals / portfolio
	let answers = $state<Record<string, string>>({});
	let busyQuestion = $state<string | null>(null);
	let busyProposal = $state<string | null>(null);
	let picking = $state<string | null>(null);
	let jobSummaries = $state<Record<string, JobSummary>>({});
	let journeyRuns = $state<Record<string, JourneyRun>>({});
	let proposalErrors = $state<Record<string, ProposalError>>({});
	let recs = $state<AuthoringRecommendation[] | null>(null);
	let analysing = $state(false);
	let recError = $state<string | null>(null);

	const canAdmin = $derived(canTenantAdmin(session));
	const canAcceptAny = $derived(canWriteAny(session, ACCEPT_ANY_ROLES));
	const adminHint = $derived(canAdmin ? undefined : writeHint('tenant_admin'));

	const titleText = $derived(view?.session.title || 'Untitled session');
	const scope = $derived(view?.session.scope ?? 'create');
	const isComplete = $derived(view?.complete ?? false);
	const openCount = $derived(view?.open_question_ids.length ?? 0);
	const turns = $derived(view ? [...view.turns].sort((a, b) => a.ord - b.ord) : []);
	const questions = $derived(view?.questions ?? []);
	const artifacts = $derived(view?.artifacts ?? []);
	const proposals = $derived(view?.proposals ?? []);
	const candidates = $derived(latestCandidates(view?.turns ?? []));

	const readyIds = $derived(chips.flatMap((c) => (c.state === 'ready' && c.artifact ? [c.artifact.id] : [])));
	const uploading = $derived(uploadsInFlight > 0 || chips.some((c) => c.state === 'uploading'));
	const hasQueued = $derived(
		artifacts.some((a) => a.state === 'queued') ||
			uploadNotice !== '' ||
			chips.some((c) => c.artifact?.state === 'queued'),
	);
	const mutationsBusy = $derived(busyQuestion !== null || busyProposal !== null || picking !== null);
	const canSend = $derived(
		view !== null &&
			canAdmin &&
			!sending &&
			!uploading &&
			!mutationsBusy &&
			(draft.trim() !== '' || readyIds.length > 0),
	);
	const sendWhy = $derived(
		!view
			? 'Pick a session first.'
			: !canAdmin
				? `${writeHint('tenant_admin')} to send.`
				: sending
					? 'Sending…'
					: uploading
						? 'Wait for the upload to finish.'
						: mutationsBusy
							? 'Another action is in progress.'
							: draft.trim() === '' && readyIds.length === 0
								? 'Type a message or attach files.'
								: undefined,
	);
	const analyseWhy = $derived(!canAdmin ? writeHint('tenant_admin') : analysing ? 'Analysing…' : null);

	// ---- view freshness -------------------------------------------------------
	// Every reload and every mutation result bumps the Latest ticket before touching `view`, so an older
	// in-flight GET can never overwrite a newer snapshot.
	async function reloadView(forId: string | null = selectedId, quiet = false) {
		if (!forId) {
			view = null;
			return;
		}
		const ticket = viewLatest.next();
		if (!quiet) {
			viewLoading = true;
			viewError = null;
		}
		try {
			const v = await api().getAuthoringSession(forId);
			if (viewLatest.stale(ticket) || selectedId !== forId) return;
			view = v;
			viewError = null;
		} catch (e) {
			if (quiet) return;
			if (viewLatest.stale(ticket) || selectedId !== forId) return;
			viewError = errText(e);
		} finally {
			if (!quiet && !viewLatest.stale(ticket)) viewLoading = false;
		}
	}

	/** Apply a mutation's authoritative session view only when it still belongs to the session on screen. */
	function applySessionView(id: string, next: SessionView): boolean {
		if (selectedId !== id) return false;
		viewLatest.next();
		view = next;
		viewError = null;
		viewLoading = false;
		return true;
	}

	/**
	 * Apply an accepted proposal to the session on screen immediately, independent of the follow-up
	 * reload: a failed GET after a successful accept must never leave the proposal rendered as open.
	 */
	function applyAcceptedProposal(id: string, p: AuthoringProposal, r: AcceptAuthoringProposalResponse) {
		if (selectedId !== id || !view) return;
		const next = r.proposal ?? { ...p, state: 'accepted' };
		const exists = view.proposals.some((x) => x.id === next.id);
		const proposals = exists
			? view.proposals.map((x) => (x.id === next.id ? next : x))
			: [...view.proposals, next];
		viewLatest.next();
		view = { ...view, proposals };
		viewError = null;
		viewLoading = false;
	}

	// ---- bounded auto-refresh while any artifact is ingesting -----------------
	const INGEST_POLL_MS = 2500;
	const INGEST_POLL_MAX = 15;
	let ingestTimer: ReturnType<typeof setTimeout> | undefined;
	let ingestPollCount = 0;
	let ingestPollFor: string | null = null;
	// once-only visible notice when the bounded poll gives up while artifacts are still ingesting
	let ingestTimedOut = $state(false);

	function stopIngestPoll() {
		if (ingestTimer !== undefined) clearTimeout(ingestTimer);
		ingestTimer = undefined;
		ingestPollCount = 0;
		ingestPollFor = null;
	}

	function syncIngestPoll() {
		const id = selectedId;
		const waiting = id !== null && view !== null && view.artifacts.some((a) => a.state === 'ingesting');
		if (!waiting) {
			if (ingestTimedOut) ingestTimedOut = false;
			stopIngestPoll();
			return;
		}
		if (ingestPollFor !== id) {
			stopIngestPoll();
			ingestPollFor = id;
			ingestTimedOut = false;
		}
		if (ingestTimer !== undefined || ingestPollCount >= INGEST_POLL_MAX) return;
		ingestTimer = setTimeout(async () => {
			ingestTimer = undefined;
			ingestPollCount += 1;
			if (!selectedId || selectedId !== id) {
				stopIngestPoll();
				return;
			}
			await reloadView(id, true);
			if (selectedId !== id) return;
			if (ingestPollCount >= INGEST_POLL_MAX && view?.artifacts.some((a) => a.state === 'ingesting')) {
				ingestTimedOut = true;
				return;
			}
			syncIngestPoll();
		}, INGEST_POLL_MS);
	}

	$effect(() => {
		// track the selection and every artifact's state
		void (selectedId !== null && view !== null && view.artifacts.some((a) => a.state === 'ingesting'));
		syncIngestPoll();
	});

	onDestroy(stopIngestPoll);

	// ---- proposal acceptance roles (mirrors the server's per-kind owning role) -----
	function acceptRolesFor(kind: string): readonly Role[] | null {
		const role = acceptRole(kind);
		if (!role) return null;
		return role === 'tenant_admin' ? ['tenant_admin'] : [role, 'tenant_admin'];
	}

	function canAcceptProposal(p: AuthoringProposal): boolean {
		const roles = acceptRolesFor(p.kind);
		return roles !== null && canWriteAny(session, roles);
	}

	function acceptBlockedReason(p: AuthoringProposal, hasOpenQuestion: boolean): string | undefined {
		if (hasOpenQuestion) return 'Answer or waive the open blocking questions first.';
		const roles = acceptRolesFor(p.kind);
		if (!roles) return 'This proposal kind cannot be accepted.';
		if (!canWriteAny(session, roles)) return writeAnyHint(roles);
		if (mutationsBusy || sending) return 'Another action is in progress.';
		return undefined;
	}

	function acceptAriaLabel(p: AuthoringProposal, detail: string, target: string): string {
		if (p.kind === 'journey_draft') {
			return target ? `Start journey draft: ${target}` : 'Start journey draft';
		}
		const context = [detail, target].filter(Boolean).join(' · ');
		const kind = proposalKindLabel(p.kind);
		return context ? `Accept ${kind}: ${context}` : `Accept ${kind}`;
	}

	function acceptErrorOf(e: unknown): ProposalError {
		if (e instanceof ApiError && e.code === 'generator_provider_missing') {
			return {
				text: 'This tenant has no generator provider bound. Configure it in Services before starting a journey draft.',
				providerMissing: true,
			};
		}
		if (e instanceof ApiError && e.code === 'open_questions') {
			return { text: 'Answer or waive the open blocking questions first.', providerMissing: false };
		}
		if (e instanceof ApiError && e.code === 'proposal_not_open') {
			return { text: 'This proposal is no longer open.', providerMissing: false };
		}
		if (e instanceof ApiError && e.code === 'proposal_missing_job') {
			return { text: 'This proposal names no job.', providerMissing: false };
		}
		return { text: errText(e), providerMissing: false };
	}

	function pickBlockedReason(picked: boolean): string | undefined {
		if (!canAdmin) return adminHint;
		if (picked) return 'A proposal for this candidate is already open.';
		if (mutationsBusy || sending) return 'Another action is in progress.';
		return undefined;
	}

	function selectSession(id: string) {
		selectedId = id;
		view = null;
		viewError = null;
		viewLoading = false;
		answers = {};
		uploadNotice = '';
		draft = '';
		jobSummaries = {};
		journeyRuns = {};
		proposalErrors = {};
		busyQuestion = null;
		busyProposal = null;
		picking = null;
		ingestTimedOut = false;
		stopIngestPoll();
		return reloadView(id);
	}

	async function refreshCurrent() {
		void sessions.refresh();
		if (selectedId) await reloadView(selectedId);
	}

	onMount(async () => {
		await sessions.refresh();
		const list = sessions.value.state === 'ok' ? sessions.value.data.sessions : [];
		const want = new URLSearchParams(window.location.search).get('session');
		const first = want ? (list.find((s) => s.id === want) ?? list[0]) : list[0];
		if (first) await selectSession(first.id);
	});

	// Keep the transcript pinned to the newest turn (only when the count changes, so scrolling up stays put).
	$effect(() => {
		const n = view?.turns.length ?? 0;
		if (n !== lastTurns) {
			lastTurns = n;
			if (feedEl) feedEl.scrollTop = feedEl.scrollHeight;
		}
	});

	async function createSession(e: SubmitEvent) {
		e.preventDefault();
		if (creating || !canAdmin) return;
		creating = true;
		const box: { v: AuthoringSession | null } = { v: null };
		const payload: CreateAuthoringSession = { scope: newScope };
		if (newTitle.trim()) payload.title = newTitle.trim();
		const ok = await guard(
			async () => {
				box.v = await api().createAuthoringSession(payload);
			},
			'Session created.',
			'Not created',
		);
		if (ok && box.v) {
			const created = box.v;
			newTitle = '';
			await sessions.refresh();
			await selectSession(created.id);
		}
		creating = false;
	}

	async function onPick(e: Event) {
		const input = e.currentTarget as HTMLInputElement;
		const picked = [...(input.files ?? [])];
		input.value = '';
		const id = selectedId;
		if (!picked.length || !id || !canAdmin || uploading) return;
		uploadNotice = '';
		ingestTimedOut = false;
		stopIngestPoll();
		const added: UploadChip[] = picked.map((file) => ({
			key: crypto.randomUUID(),
			name: file.name,
			state: 'uploading',
		}));
		chipsBy = { ...chipsBy, [id]: [...(chipsBy[id] ?? []), ...added] };
		// read back through the state proxy so later mutations (artifact/state) stay reactive
		const mine = chipsBy[id]!.slice(-added.length);
		uploadsBy = { ...uploadsBy, [id]: (uploadsBy[id] ?? 0) + 1 };
		try {
			const r = await api().uploadAuthoringAttachments(id, picked);
			const byName = new Map(r.artifacts.map((a) => [a.file_name, a]));
			mine.forEach((chip, i) => {
				const a = r.artifacts[i] ?? byName.get(picked[i]!.name);
				if (a) {
					chip.artifact = a;
					chip.name = a.file_name;
					chip.state = 'ready';
				} else {
					chip.state = 'error';
					chip.error = 'No artifact came back.';
				}
			});
			if (selectedId === id) {
				if (r.artifacts.some((a) => a.state === 'queued')) uploadNotice = QUEUED_NOTICE;
				await reloadView(id);
			}
		} catch (err) {
			const msg = errText(err);
			for (const chip of mine) {
				chip.state = 'error';
				chip.error = msg;
			}
			toast(`Not uploaded: ${msg}`, 'err');
			// a mid-batch failure may still have stored earlier files: show what the server has and
			// mark the chips whose file the server did store as ready again
			if (selectedId === id) {
				await reloadView(id);
				if (selectedId === id && view) {
					const byName = new Map(view.artifacts.map((a) => [a.file_name, a]));
					for (const chip of mine) {
						const a = byName.get(chip.name);
						if (a && chip.state === 'error') {
							chip.artifact = a;
							chip.name = a.file_name;
							chip.state = 'ready';
							chip.error = undefined;
						}
					}
				}
			}
		} finally {
			const left = (uploadsBy[id] ?? 1) - 1;
			const next = { ...uploadsBy };
			if (left > 0) next[id] = left;
			else delete next[id];
			uploadsBy = next;
		}
	}

	function dropChip(key: string) {
		const id = selectedId;
		if (!id) return;
		const list = chipsBy[id] ?? [];
		const chip = list.find((c) => c.key === key);
		if (!chip || chip.state === 'uploading') return;
		chipsBy = { ...chipsBy, [id]: list.filter((c) => c.key !== key) };
	}

	async function sendMessage(e?: SubmitEvent) {
		e?.preventDefault();
		const id = selectedId;
		if (!id || !view || !canSend) return;
		const text = draft.trim();
		const attachments = readyIds;
		sendingBy = { ...sendingBy, [id]: true };
		const box: { v: SendAuthoringMessageResponse | null } = { v: null };
		const ok = await guard(
			async () => {
				box.v = await api().sendAuthoringMessage(id, { text, attachments, stream: false });
			},
			'Message sent.',
			'Send failed',
		);
		if (ok) {
			if (box.v) {
				if (applySessionView(id, box.v.session)) {
					draft = '';
					chipsBy = { ...chipsBy, [id]: [] };
					uploadNotice = '';
				}
			} else if (selectedId === id) {
				await reloadView(id);
			}
			void sessions.refresh();
		} else {
			// The route stores the admin turn before resolving the provider, so a failed or uncertain send
			// may still have persisted it: reload so the stored turn and any assistant error are visible.
			if (selectedId === id) await reloadView(id);
			void sessions.refresh();
		}
		const next = { ...sendingBy };
		delete next[id];
		sendingBy = next;
	}

	async function answerQuestion(q: AuthoringQuestion, waive: boolean) {
		const id = selectedId;
		if (!id || !canAdmin || mutationsBusy || sending) return;
		const text = (answers[q.id] ?? '').trim();
		if (!waive && !text) return;
		busyQuestion = q.id;
		const box: { v: AnswerAuthoringQuestionResponse | null } = { v: null };
		const ok = await guard(
			async () => {
				box.v = await api().answerAuthoringQuestion(id, q.id, waive ? { waive: true } : { answer: text });
			},
			waive ? 'Question waived (recorded).' : 'Answer saved.',
			waive ? 'Not waived' : 'Not saved',
		);
		if (ok) answers = { ...answers, [q.id]: '' };
		// Reload on success and failure: a failed answer may have opened/changed blocking questions.
		if (selectedId === id) await reloadView(id);
		if (busyQuestion === q.id) busyQuestion = null;
	}

	async function pickCandidate(c: AuthoringCandidate, key: string) {
		const id = selectedId;
		if (!id || !canAdmin || scope === 'review' || mutationsBusy || sending) return;
		picking = key;
		const box: { v: DraftAuthoringProposalResponse | null } = { v: null };
		const ok = await guard(
			async () => {
				box.v = await api().draftAuthoringProposal(id, {
					industry: c.industry,
					department: c.department,
				});
			},
			'Proposal drafted.',
			'Not drafted',
		);
		if (ok && box.v) {
			applySessionView(id, box.v.session);
			void sessions.refresh();
		} else if (selectedId === id) {
			await reloadView(id);
		}
		if (picking === key) picking = null;
	}

	async function acceptProposal(p: AuthoringProposal) {
		const id = selectedId;
		if (!id || mutationsBusy || !canAcceptProposal(p)) return;
		if ((p.open_question_ids ?? []).length > 0) return;
		busyProposal = p.id;
		if (proposalErrors[p.id]) {
			const next = { ...proposalErrors };
			delete next[p.id];
			proposalErrors = next;
		}
		const box: { v: AcceptAuthoringProposalResponse | null; err: unknown } = { v: null, err: null };
		const ok = await guard(
			async () => {
				try {
					box.v = await api().acceptAuthoringProposal(p.id);
				} catch (e) {
					box.err = e;
					throw e;
				}
			},
			p.kind === 'journey_draft' ? 'Journey draft started.' : 'Proposal accepted.',
			'Not accepted',
		);
		if (selectedId === id) {
			if (ok && box.v) {
				const res = box.v;
				if (p.kind === 'create_job' && res.job) {
					jobSummaries = { ...jobSummaries, [p.id]: res.job };
				}
				if (p.kind === 'journey_draft') {
					const result =
						res.proposal?.result && typeof res.proposal.result === 'object' ? res.proposal.result : {};
					const runId =
						typeof res.run_id === 'number'
							? res.run_id
							: typeof result.run_id === 'number'
								? result.run_id
								: null;
					const jobKey =
						typeof res.job_key === 'string' && res.job_key
							? res.job_key
							: typeof result.job_key === 'string'
								? result.job_key
								: '';
					if (runId !== null && jobKey) {
						journeyRuns = { ...journeyRuns, [p.id]: { jobKey, runId } };
					}
				}
				applyAcceptedProposal(id, p, res);
				await reloadView(id);
				void sessions.refresh();
			} else {
				if (box.err) proposalErrors = { ...proposalErrors, [p.id]: acceptErrorOf(box.err) };
				await reloadView(id);
				void sessions.refresh();
			}
		}
		if (busyProposal === p.id) busyProposal = null;
	}

	async function analysePortfolio() {
		if (!canAdmin || analysing) return;
		analysing = true;
		recError = null;
		try {
			const r: AuthoringPortfolioResponse = await api().analyseAuthoringPortfolio();
			recs = r.recommendations ?? [];
			toast('Portfolio analysed (read-only).');
		} catch (e) {
			recs = null;
			recError = errText(e);
		} finally {
			analysing = false;
		}
	}
</script>

<PageHead
	id="admin-assistant"
	sub="Describe the job you want, attach the documents you already have, answer the assistant's questions, and accept the configuration it proposes. Portfolio analysis suggests jobs to split or combine."
>
	{#snippet actions()}
		<button class="btn" type="button" onclick={() => void refreshCurrent()}>Refresh</button>
	{/snippet}
</PageHead>

{#if !canAdmin}
	<Callout kind="info" title={canAcceptAny ? 'Limited access' : 'Read only'}>
		<span>
			Reading sessions, transcripts, questions and proposals is open to tenant members. {writeHint(
				'tenant_admin',
			)}
			to create sessions, send messages or upload files. Accepting a proposal needs the role that owns its kind
			(selection: {ROLE_LABEL.release_manager}; knowledge kind and journey draft:
			{ROLE_LABEL.job_designer}; create job: {ROLE_LABEL.tenant_admin}).
		</span>
	</Callout>
{/if}

<div class="grid ah-layout">
	<Card title="Sessions" sub="One conversation per job to create or review.">
		<form class="stack new-session" onsubmit={createSession}>
			<label class="field">
				<span class="label">Title</span>
				<input
					class="input"
					type="text"
					bind:value={newTitle}
					placeholder="e.g. Returns desk agent"
					maxlength="200"
					disabled={!canAdmin || creating}
				/>
			</label>
			<div class="field">
				<label class="label" for="session-scope">Scope</label>
				<Select
					id="session-scope"
					class="input"
					options={SCOPES}
					labelOf={(s) => (s === 'create' ? 'Create a new job' : 'Review existing jobs')}
					bind:value={newScope}
					disabled={!canAdmin || creating}
				/>
			</div>
			<button class="btn primary" type="submit" disabled={!canAdmin || creating} title={adminHint}>
				{creating ? 'Creating…' : 'New session'}
			</button>
		</form>
		<div class="session-list" data-testid="authoring-sessions">
			<LoadState resource={sessions}>
				{#snippet children(d)}
					{#if d.sessions.length === 0}
						<div class="empty">No sessions yet. Create one above.</div>
					{:else}
						<ul class="list-plain">
							{#each d.sessions as s (s.id)}
								<li class="session-row">
									<button
										type="button"
										class="session-btn"
										class:on={selectedId === s.id}
										aria-pressed={selectedId === s.id}
										onclick={() => void selectSession(s.id)}
									>
										<span class="session-title">{s.title || 'Untitled session'}</span>
										<span class="session-meta">
											<Chip text={scopeLabel(s.scope)} variant={s.scope === 'review' ? 'work' : 'accent'} />
											<span class="muted small">{when(s.updated_at)}</span>
										</span>
									</button>
								</li>
							{/each}
						</ul>
					{/if}
				{/snippet}
			</LoadState>
		</div>
	</Card>

	<div class="stack">
		{#if !selectedId}
			<Card title="No session selected">
				<div class="empty">Pick a session on the left or create one to start.</div>
			</Card>
		{:else if viewError}
			<div role="alert">
				<Callout kind="err" title="Could not load the session">
					<span>
						{viewError}
						<button class="btn sm" type="button" onclick={() => void reloadView(selectedId)}>
							Try again
						</button>
					</span>
				</Callout>
			</div>
		{:else if !view}
			{#if viewLoading}
				<p class="muted" role="status">Loading session…</p>
			{/if}
		{/if}

		{#if view}
			<Card
				title={titleText}
				sub={`Started ${when(view.session.created_at)} · updated ${when(view.session.updated_at)}`}
			>
				{#snippet actions()}
					<span class="state-chips" data-testid="authoring-state">
						<Chip text={scopeLabel(scope)} variant={scope === 'review' ? 'work' : 'accent'} />
						{#if openCount > 0}
							<Chip text={`${openCount} open question${openCount === 1 ? '' : 's'}`} variant="warn" />
						{:else if isComplete}
							<Chip text="complete" variant="ok" />
						{:else}
							<Chip text="no proposal yet" variant="muted" />
						{/if}
					</span>
					{#if viewLoading}<span class="muted small">Refreshing…</span>{/if}
				{/snippet}

				<div
					class="transcript"
					bind:this={feedEl}
					data-testid="authoring-transcript"
					role="log"
					aria-live="polite"
					aria-relevant="additions text"
					aria-label="Conversation"
				>
					{#if turns.length === 0}
						<div class="empty">
							No messages yet. Describe the business and upload the documents you already have.
						</div>
					{:else}
						{#each turns as t (t.id)}
							{@const mine = t.role === 'admin'}
							{@const calls = toolCallsOf(t)}
							{@const attNames = attachmentNamesOf(t.attachments, artifacts)}
							<article class="turn" class:mine data-role={t.role}>
								<header>
									<strong>{mine ? 'You' : 'Assistant'}</strong>
									<time datetime={t.created_at}>{when(t.created_at)}</time>
									{#if t.provider || t.model}
										<span class="muted mono">{[t.provider, t.model].filter(Boolean).join(' · ')}</span>
									{/if}
								</header>
								<Markdown text={t.text} />
								{#if attNames.length}
									<div class="tmeta muted small" data-testid="turn-attachments">
										Attached: {attNames.join(', ')}
									</div>
								{/if}
								{#if calls.length}
									<details class="payload tmeta tools">
										<summary>Tool calls ({calls.length})</summary>
										<ul class="tool-list">
											{#each calls as tc, i (i)}
												<li class="tool-row" data-status={tc.status}>
													<span class="mono">{tc.tool}</span>
													<Chip text={tc.status} variant={toolStatusVariant(tc.status)} />
													{#if tc.note}<span class="muted small tc-note">{tc.note}</span>{/if}
												</li>
											{/each}
										</ul>
									</details>
								{/if}
							</article>
						{/each}
					{/if}
				</div>

				{#if candidates.length}
					<section class="candidates" data-testid="authoring-candidates">
						<h3 class="sub-h">Classification candidates</h3>
						{#if scope === 'review'}
							<p class="muted small review-note">
								Review sessions target an existing job; classification candidates are display-only here.
							</p>
						{/if}
						<ul class="list-plain">
							{#each candidates as c, ci (`${c.industry}/${c.department}/${ci}`)}
								{@const ck = `${c.industry}/${c.department}/${ci}`}
								{@const picked = openCreateJobFor(proposals, c) !== null}
								{@const pickWhy = pickBlockedReason(picked)}
								<li class="cand">
									<div class="cand-head">
										<strong class="mono">{c.industry} / {c.department}</strong>
										<span class="muted small">{confidenceText(c.confidence)}</span>
										{#if c.prior_match}
											<Chip text="matches company profile" variant="ok" />
										{:else}
											<Chip
												text="differs from company profile"
												variant="warn"
												title="The tenant's company profile names another industry"
											/>
										{/if}
										{#if scope !== 'review'}
											<button
												class="btn sm primary use-cand"
												type="button"
												aria-label={picked
													? `Picked candidate ${c.industry} / ${c.department}`
													: `Use candidate ${c.industry} / ${c.department}`}
												disabled={pickWhy !== undefined}
												title={pickWhy}
												onclick={() => void pickCandidate(c, ck)}
											>
												{picking === ck ? 'Drafting…' : picked ? 'Picked' : 'Use this candidate'}
											</button>
										{/if}
									</div>
									{#if c.layer_keys.length}
										<div class="cand-row">
											<span class="muted small">Layers:</span>
											<span class="mono small">{c.layer_keys.join(', ')}</span>
										</div>
									{/if}
									{#if c.axis_values.length}
										<ul class="axis-list">
											{#each c.axis_values as a, ai (ai)}
												<li>
													<span class="mono">{a.axis}</span> = <span class="mono">{a.value}</span>
													{#if a.why}<span class="muted small"> — {a.why}</span>{/if}
												</li>
											{/each}
										</ul>
									{/if}
									{#if c.evidence.length}
										<ul class="evidence">
											{#each c.evidence as ev, ei (ei)}
												<li>
													<span class="mono">{ev.kind}</span>
													{ev.quote}{#if ev.source}<span class="muted"> ({ev.source})</span>{/if}
												</li>
											{/each}
										</ul>
									{/if}
								</li>
							{/each}
						</ul>
					</section>
				{/if}

				{#if artifacts.length || hasQueued}
					<div class="artifacts" data-testid="authoring-artifacts">
						<h3 class="sub-h">Uploaded files</h3>
						{#if hasQueued}
							<Callout kind="gap" title="Some files are queued">
								<span>{QUEUED_NOTICE}</span>
							</Callout>
						{/if}
						{#if ingestTimedOut}
							<Callout kind="info" title="Still ingesting">
								<span>Still ingesting — this can take a few minutes. Use Refresh to check again.</span>
							</Callout>
						{/if}
						{#if artifacts.length}
							<ul class="list-plain">
								{#each artifacts as a (a.id)}
									<li>
										<span>
											<span class="mono">{a.file_name}</span>
											<span class="cell-sub">
												{a.ext || 'file'} · {fmtBytes(a.bytes)}{a.error
													? ` · ${a.error}`
													: ''}{a.strata_ingest_job_id ? ` · ingest ${a.strata_ingest_job_id}` : ''}{a
													.document_ids.length
													? ` · ${a.document_ids.length} document${a.document_ids.length === 1 ? '' : 's'}`
													: ''}
											</span>
										</span>
										<span class="meta-row">
											{#if a.state === 'queued'}
												<Chip
													text="queued"
													variant="warn"
													title="Audio/video is recorded as queued only — bytes are not stored or ingested yet"
												/>
											{:else}
												<Chip text={a.state} variant={artifactVariant(a.state)} />
											{/if}
											{#if a.topic_keys.length}
												<span class="muted mono">{a.topic_keys.join(', ')}</span>
											{/if}
										</span>
									</li>
								{/each}
							</ul>
						{/if}
					</div>
				{/if}

				<form class="composer" onsubmit={sendMessage}>
					<label class="field">
						<span class="label">Message</span>
						<textarea
							class="input"
							rows="3"
							bind:value={draft}
							disabled={!canAdmin || sending}
							placeholder="Describe your business, the job you want, or what to review…"></textarea>
					</label>
					{#if chips.length}
						<ul class="attachments" aria-label="Files for the next message">
							{#each chips as c (c.key)}
								<li class="att" class:bad={c.state === 'error'}>
									<Icon name="file" size={13} />
									<span class="att-name">{c.name}</span>
									{#if c.state === 'uploading'}
										<span class="muted small">uploading…</span>
									{:else if c.state === 'error'}
										<span class="att-err" role="alert">{c.error}</span>
									{:else if c.artifact}
										<Chip text={c.artifact.state} variant={artifactVariant(c.artifact.state)} />
									{/if}
									<button
										type="button"
										class="att-x"
										aria-label={`Hide ${c.name} from this message composer (it stays part of the session's files)`}
										disabled={c.state === 'uploading'}
										title={c.state === 'uploading'
											? 'Wait for the upload to finish.'
											: `Hide ${c.name} from this message composer (it stays part of the session's files)`}
										onclick={() => dropChip(c.key)}
									>
										<Icon name="x" size={12} />
									</button>
								</li>
							{/each}
						</ul>
					{/if}
					<div class="row comp-foot">
						<input
							bind:this={picker}
							class="pick"
							type="file"
							multiple
							aria-label="Choose files to upload"
							disabled={!canAdmin || uploading || sending}
							onchange={onPick}
						/>
						<button
							type="button"
							class="btn sm"
							disabled={!canAdmin || uploading || sending}
							title={adminHint ?? 'Attach documents, images, audio or video'}
							onclick={() => picker?.click()}
						>
							<Icon name="paperclip" size={15} /> Attach files
						</button>
						<span class="muted small"> Documents and images are ingested; audio/video is queued. </span>
						<button class="btn primary send" type="submit" disabled={!canSend} title={sendWhy}>
							{sending ? 'Sending…' : 'Send'}
						</button>
					</div>
					{#if !canSend && sendWhy && !sending}
						<span class="muted small">{sendWhy}</span>
					{/if}
				</form>
			</Card>

			<div class="grid g2">
				<Card
					title="Questions"
					sub="Where the assistant has doubt. A blocking question keeps the session incomplete until answered or waived."
				>
					{#if questions.length === 0}
						<div class="empty">No questions asked yet.</div>
					{:else}
						<ul class="list-plain" data-testid="authoring-questions">
							{#each questions as q (q.id)}
								<li class="q">
									<div class="q-head">
										<span class="mono">{q.field}</span>
										{#if q.blocking}<Chip text="blocking" variant="warn" />{/if}
										<Chip text={q.state} variant={questionVariant(q.state)} />
									</div>
									<p class="q-prompt">{q.prompt}</p>
									{#if q.state === 'asked'}
										{@const qBusy = mutationsBusy || sending}
										{@const qLabel = `${q.field || 'question'}: ${q.prompt}`}
										<div class="q-answer">
											<label class="field">
												<span class="label">Answer</span>
												<input
													class="input"
													type="text"
													aria-label={`Answer ${qLabel}`}
													value={answers[q.id] ?? ''}
													disabled={!canAdmin || qBusy}
													placeholder="Your answer"
													oninput={(e) => (answers[q.id] = e.currentTarget.value)}
												/>
											</label>
											<div class="row">
												<button
													class="btn sm primary"
													type="button"
													aria-label={busyQuestion === q.id
														? `Saving answer ${qLabel}`
														: `Submit answer ${qLabel}`}
													disabled={!canAdmin || qBusy || !(answers[q.id] ?? '').trim()}
													title={adminHint}
													onclick={() => void answerQuestion(q, false)}
												>
													{busyQuestion === q.id ? 'Saving…' : 'Answer'}
												</button>
												<button
													class="btn sm"
													type="button"
													aria-label={`Waive ${qLabel}`}
													disabled={!canAdmin || qBusy}
													title={adminHint}
													onclick={() => void answerQuestion(q, true)}
												>
													Waive
												</button>
											</div>
										</div>
									{:else if q.state === 'answered'}
										<p class="q-result">
											Answered: {q.answer ?? '—'}
											<span class="muted small">
												({q.answered_by ?? 'someone'}, {when(q.answered_at)})
											</span>
										</p>
									{:else if q.state === 'waived'}
										<p class="q-result muted">
											Waived{q.answered_by ? ` by ${q.answered_by}` : ''}{q.answered_at
												? ` · ${when(q.answered_at)}`
												: ''}; the proposal names it as waived.
										</p>
									{/if}
								</li>
							{/each}
						</ul>
					{/if}
					{#if openCount > 0}
						<p class="muted small note-line">
							Not complete: {openCount} blocking question{openCount === 1 ? '' : 's'} still open.
							{view.open_question_ids.length ? ` Open: ${view.open_question_ids.join(', ')}` : ''}
						</p>
					{/if}
					{#if view.waived_question_ids.length}
						<p class="muted small note-line">
							Waived: <span class="mono">{view.waived_question_ids.join(', ')}</span>
						</p>
					{/if}
				</Card>

				<Card
					title="Proposals"
					sub="Suggested configurations and the provenance of every field. Accepting applies through the ordinary handler (or starts a generator run for a journey draft)."
				>
					{#if proposals.length === 0}
						<div class="empty">No proposals yet.</div>
					{:else}
						<ul class="list-plain" data-testid="authoring-proposals">
							{#each proposals as p (p.id)}
								{@const sug = suggestionsOf(p.payload)}
								{@const wa = waivedIdsOf(p.payload, p)}
								{@const sel = selectionOf(p.payload)}
								{@const savedJob = p.kind === 'create_job' ? createdJobOf(p) : null}
								{@const summaryJob = p.kind === 'create_job' ? (jobSummaries[p.id] ?? null) : null}
								{@const job = savedJob
									? { key: savedJob.key, label: savedJob.label || summaryJob?.label || '' }
									: summaryJob
										? { key: summaryJob.key, label: summaryJob.label }
										: null}
								{@const target = job
									? proposalTarget({ ...p, payload: { ...p.payload, job_key: job.key } })
									: proposalTarget(p)}
								{@const detail = proposalDetail(p)}
								{@const openQ = p.open_question_ids ?? []}
								{@const role = acceptRole(p.kind)}
								{@const acceptable = role !== null}
								{@const blocked = acceptable ? acceptBlockedReason(p, openQ.length > 0) : undefined}
								{@const run = journeyRunOf(p) ?? journeyRuns[p.id] ?? null}
								{@const err = proposalErrors[p.id]}
								<li class="prop">
									<div class="prop-head">
										<Chip text={proposalKindLabel(p.kind)} variant="accent" title={p.kind} />
										<Chip text={p.state} variant={proposalVariant(p.state)} />
										{#if p.state === 'open' && acceptable}
											<button
												class="btn sm primary accept"
												type="button"
												aria-label={acceptAriaLabel(p, detail, target)}
												disabled={blocked !== undefined}
												title={blocked}
												onclick={() => void acceptProposal(p)}
											>
												{busyProposal === p.id
													? p.kind === 'journey_draft'
														? 'Starting…'
														: 'Accepting…'
													: p.kind === 'journey_draft'
														? 'Start journey draft'
														: 'Accept'}
											</button>
										{:else if p.state === 'open'}
											<span class="muted small">Draft only — not accepted here.</span>
										{/if}
									</div>
									{#if target}
										<div class="muted small mono prop-target">{target}</div>
									{/if}
									{#if detail}
										<div class="muted small prop-detail">{detail}</div>
									{/if}
									{#if err}
										<div class="prop-error" role="alert" data-testid="proposal-error">
											<span>{err.text}</span>
											{#if err.providerMissing}
												<a href={PROVIDERS_LINK}>Set up a generator model in Services</a>
											{/if}
										</div>
									{/if}
									{#if job}
										<div class="muted small prop-result" data-testid="created-job">
											Created job:
											<a href={`/admin/jobs/${encodeURIComponent(job.key)}`}>{job.label || job.key}</a>
											<span class="mono"> · {job.key}</span>
										</div>
									{/if}
									{#if run}
										<div class="muted small prop-result" data-testid="journey-run">
											Generator run <span class="mono">#{run.runId}</span> ·
											<a href={tenantRunHref(run.jobKey, run.runId)} data-testid="journey-run-link">
												open run {run.runId}
											</a>
										</div>
									{/if}
									{#if p.accepted_by || p.ledger_id}
										<div class="muted small">
											Accepted{p.accepted_by ? ` by ${p.accepted_by}` : ''}{p.accepted_at
												? ` · ${when(p.accepted_at)}`
												: ''}{p.ledger_id ? ` · ledger ${p.ledger_id}` : ''}
										</div>
									{/if}
									{#if sug.length}
										<ul class="suggestions">
											{#each sug as s (s.field)}
												<li class="sug">
													<div class="sug-head">
														<span class="mono sug-field">{s.field}</span>
														<Chip
															text={s.source}
															variant={sourceVariant(s.source)}
															title="Where this suggested value came from"
														/>
														<span class="muted small">{confidenceText(s.confidence)}</span>
													</div>
													<div class="sug-value"><code>{valueText(s.value)}</code></div>
													{#if s.evidence && s.evidence.length}
														<ul class="evidence">
															{#each s.evidence as ev, i (i)}
																<li>
																	<span class="mono">{ev.kind}</span>
																	{ev.quote}{#if ev.source}<span class="muted"> ({ev.source})</span>{/if}
																</li>
															{/each}
														</ul>
													{/if}
												</li>
											{/each}
										</ul>
									{/if}
									{#if openQ.length}
										<p class="muted small note-line">
											Open blocking questions: <span class="mono">{openQ.join(', ')}</span>
										</p>
									{/if}
									{#if wa.length}
										<p class="muted small note-line">
											Waived questions: <span class="mono">{wa.join(', ')}</span>
										</p>
									{/if}
									{#if sel !== null}
										<details class="payload">
											<summary>Selection</summary>
											<JsonView value={sel} />
										</details>
									{/if}
									<details class="payload">
										<summary>Full payload</summary>
										<JsonView value={p.payload} />
									</details>
								</li>
							{/each}
						</ul>
					{/if}
				</Card>
			</div>
		{/if}

		<Card
			title="Portfolio analysis"
			sub="Read-only advice over the tenant's existing jobs: jobs to combine, jobs to split, knowledge kinds no store satisfies, and low-volume duplicates. Nothing is created, archived or changed."
		>
			{#snippet actions()}
				<ActionButton primary disabledReason={analyseWhy} onclick={() => void analysePortfolio()}>
					{analysing ? 'Analysing…' : 'Analyse portfolio'}
				</ActionButton>
			{/snippet}
			{#if recError}
				<div role="alert">
					<Callout kind="err" title="Analysis failed">
						<span>{recError}</span>
					</Callout>
				</div>
			{/if}
			{#if recs === null}
				{#if !recError}
					<div class="empty">
						Run the analysis to see split or combine recommendations for the tenant's jobs.
					</div>
				{/if}
			{:else if recs.length === 0}
				<div class="empty">
					No recommendations: the tenant's jobs do not overlap enough to split or combine.
				</div>
			{:else}
				<ul class="list-plain" data-testid="authoring-recommendations">
					{#each recs as r (r.id)}
						{@const jobs = recommendationJobs(r)}
						<li class="rec">
							<div class="rec-head">
								<Chip text={recommendationKindLabel(r.kind)} variant={recommendationVariant(r.kind)} />
								<span class="chip muted">{r.status}</span>
								<span class="muted small">updated {when(r.updated_at)}</span>
							</div>
							<div class="rec-ids">
								<span class="muted small">Jobs:</span>
								{#each jobs as j (j.id)}
									<span class="chip" title={j.label || undefined}>{j.key}</span>
								{:else}
									<span class="muted small">—</span>
								{/each}
							</div>
							{#if evidencePairs(r.evidence).length}
								<KeyValues pairs={evidencePairs(r.evidence)} />
							{/if}
						</li>
					{/each}
				</ul>
			{/if}
		</Card>
	</div>
</div>

<style>
	.ah-layout {
		grid-template-columns: minmax(230px, 300px) minmax(0, 1fr);
	}
	.small {
		font-size: 12px;
	}
	.new-session {
		margin-bottom: 12px;
	}
	.session-list {
		border-top: 1px solid var(--line-2);
		padding-top: 6px;
	}
	.session-row {
		padding: 0;
		border-bottom: 1px solid var(--line-2);
	}
	.session-btn {
		all: unset;
		box-sizing: border-box;
		display: grid;
		gap: 4px;
		width: 100%;
		padding: 8px;
		border-radius: 6px;
		cursor: pointer;
	}
	.session-btn:hover,
	.session-btn.on {
		background: var(--sunk);
	}
	.session-btn.on {
		box-shadow: inset 3px 0 0 var(--accent);
	}
	.session-btn:focus-visible {
		outline: 2px solid var(--accent);
	}
	.session-title {
		font-weight: 500;
		overflow-wrap: anywhere;
	}
	.session-meta {
		display: inline-flex;
		align-items: center;
		gap: 6px;
		flex-wrap: wrap;
	}
	.transcript {
		display: grid;
		gap: 10px;
		max-height: 46vh;
		overflow-y: auto;
		padding: 4px 2px 8px;
	}
	.turn {
		border: 1px solid var(--line);
		border-radius: 8px;
		padding: 8px 12px;
		background: var(--bg);
		max-width: 92%;
		min-width: 0;
	}
	.turn.mine {
		justify-self: end;
		background: var(--sunk);
	}
	.turn header {
		display: flex;
		gap: 8px;
		align-items: baseline;
		flex-wrap: wrap;
		margin-bottom: 4px;
	}
	.turn time {
		color: var(--muted);
		font-size: 11.5px;
	}
	.tmeta {
		margin-top: 6px;
	}
	.composer {
		display: grid;
		gap: 8px;
		border-top: 1px solid var(--line-2);
		padding-top: 12px;
		margin-top: 12px;
	}
	.pick {
		position: absolute;
		width: 1px;
		height: 1px;
		padding: 0;
		margin: -1px;
		overflow: hidden;
		clip: rect(0 0 0 0);
		white-space: nowrap;
		border: 0;
		opacity: 0;
	}
	.comp-foot {
		gap: 8px;
	}
	.send {
		margin-left: auto;
	}
	.attachments {
		list-style: none;
		margin: 0;
		padding: 0;
		display: flex;
		flex-wrap: wrap;
		gap: 6px;
	}
	.att {
		display: inline-flex;
		align-items: center;
		gap: 5px;
		max-width: 100%;
		border: 1px solid var(--line);
		border-radius: 999px;
		padding: 2px 4px 2px 9px;
		background: var(--bg);
		font-size: 12px;
	}
	.att.bad {
		border-color: var(--err);
	}
	.att-name {
		overflow: hidden;
		text-overflow: ellipsis;
		white-space: nowrap;
		max-width: 180px;
	}
	.att-err {
		color: var(--err);
	}
	.att-x {
		border: 0;
		background: transparent;
		cursor: pointer;
		display: grid;
		place-items: center;
		padding: 3px;
		border-radius: 50%;
	}
	.candidates {
		border-top: 1px solid var(--line-2);
		margin-top: 10px;
		padding-top: 6px;
	}
	.cand {
		display: grid;
		gap: 5px;
		padding: 6px 0;
		border-bottom: 1px solid var(--line-2);
	}
	.cand:last-child {
		border-bottom: 0;
	}
	.cand-head {
		display: flex;
		align-items: center;
		gap: 6px;
		flex-wrap: wrap;
	}
	.cand-row {
		display: flex;
		align-items: baseline;
		gap: 6px;
		flex-wrap: wrap;
	}
	.use-cand {
		margin-left: auto;
	}
	.axis-list {
		margin: 0;
		padding-left: 18px;
		font-size: 12px;
	}
	.artifacts {
		border-top: 1px solid var(--line-2);
		margin-top: 10px;
		padding-top: 6px;
	}
	.sub-h {
		font-size: 13px;
		margin: 8px 0 4px;
	}
	.meta-row {
		display: inline-flex;
		align-items: center;
		gap: 6px;
		flex-wrap: wrap;
	}
	.q {
		display: grid;
		gap: 6px;
	}
	.q-head {
		display: flex;
		align-items: center;
		gap: 6px;
		flex-wrap: wrap;
	}
	.q-prompt {
		margin: 0;
	}
	.q-answer {
		display: grid;
		gap: 6px;
	}
	.q-result {
		margin: 0;
	}
	.note-line {
		margin: 8px 0 0;
	}
	.prop {
		display: grid;
		gap: 6px;
	}
	.prop-head {
		display: flex;
		align-items: center;
		gap: 6px;
		flex-wrap: wrap;
	}
	.accept {
		margin-left: auto;
	}
	.prop-target {
		overflow-wrap: anywhere;
	}
	.prop-detail {
		overflow-wrap: anywhere;
	}
	.suggestions {
		list-style: none;
		margin: 0;
		padding: 0;
		display: grid;
		gap: 8px;
	}
	.sug {
		border: 1px solid var(--line-2);
		border-radius: 6px;
		padding: 6px 8px;
		display: grid;
		gap: 4px;
		background: var(--bg);
	}
	.sug-head {
		display: flex;
		align-items: center;
		gap: 6px;
		flex-wrap: wrap;
	}
	.sug-field {
		font-weight: 600;
	}
	.sug-value code {
		display: inline-block;
		max-width: 100%;
		overflow-wrap: anywhere;
	}
	.evidence {
		margin: 0;
		padding-left: 18px;
		font-size: 12px;
		color: var(--muted);
	}
	.payload {
		font-size: 12.5px;
	}
	.payload summary {
		cursor: pointer;
		color: var(--muted);
	}
	.state-chips {
		display: inline-flex;
		align-items: center;
		gap: 6px;
		flex-wrap: wrap;
	}
	.review-note {
		margin: 4px 0 6px;
	}
	.tools summary {
		cursor: pointer;
		color: var(--muted);
	}
	.tool-list {
		list-style: none;
		margin: 6px 0 0;
		padding: 0;
		display: grid;
		gap: 4px;
	}
	.tool-row {
		display: flex;
		align-items: baseline;
		gap: 6px;
		flex-wrap: wrap;
	}
	.tc-note {
		overflow-wrap: anywhere;
	}
	.prop-error {
		color: var(--err);
		font-size: 12.5px;
		overflow-wrap: anywhere;
	}
	.prop-result {
		overflow-wrap: anywhere;
	}
	.rec {
		display: grid;
		gap: 6px;
	}
	.rec-head {
		display: flex;
		align-items: center;
		gap: 6px;
		flex-wrap: wrap;
	}
	.rec-ids {
		display: flex;
		align-items: center;
		gap: 6px;
		flex-wrap: wrap;
	}
	@media (max-width: 1000px) {
		.ah-layout {
			grid-template-columns: minmax(0, 1fr);
		}
	}
</style>

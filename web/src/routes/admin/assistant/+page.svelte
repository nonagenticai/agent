<script lang="ts">
	// Job authoring assistant (admin-assistant): the tenant admin describes the business in chat, attaches the
	// documents they already have, answers (or waives) the assistant's doubts, accepts a proposed job configuration
	// (written through the ordinary handler) and asks for read-only portfolio split/combine advice.
	// Reads are open to any tenant member; creating a session, messaging, uploading, answering, accepting and the
	// portfolio analysis need tenant_admin. Every write goes through the authoring API — the page never calls fetch.
	import { onMount } from 'svelte';
	import { api, guard, guardOutcome } from '$lib/app.svelte';
	import { session } from '$lib/auth/session.svelte';
	import { canTenantAdmin, writeHint } from '$lib/auth/roles';
	import { Latest, Resource } from '$lib/load.svelte';
	import { fmtBytes } from '$lib/tenant/retrieval';
	import { errText, when } from '$lib/tenant/ui';
	import { toast } from '$lib/ui/toaster.svelte';
	import type {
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
		QUEUED_NOTICE,
		artifactVariant,
		confidenceText,
		evidencePairs,
		latestCandidates,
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
	let sending = $state(false);
	let chips = $state<UploadChip[]>([]);
	let uploadNotice = $state('');
	let picker = $state<HTMLInputElement | null>(null);
	let feedEl = $state<HTMLDivElement | null>(null);
	let lastTurns = 0;

	// ---- questions / proposals / portfolio
	let answers = $state<Record<string, string>>({});
	let busyQuestion = $state<string | null>(null);
	let busyProposal = $state<string | null>(null);
	let picking = $state<string | null>(null);
	let recs = $state<AuthoringRecommendation[] | null>(null);
	let analysing = $state(false);
	let recError = $state<string | null>(null);

	const canAdmin = $derived(canTenantAdmin(session));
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
	const uploading = $derived(chips.some((c) => c.state === 'uploading'));
	const hasQueued = $derived(
		artifacts.some((a) => a.state === 'queued') ||
			uploadNotice !== '' ||
			chips.some((c) => c.artifact?.state === 'queued'),
	);
	const canSend = $derived(
		view !== null && canAdmin && !sending && !uploading && (draft.trim() !== '' || readyIds.length > 0),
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
						: draft.trim() === '' && readyIds.length === 0
							? 'Type a message or attach files.'
							: undefined,
	);
	const analyseWhy = $derived(!canAdmin ? writeHint('tenant_admin') : analysing ? 'Analysing…' : null);

	async function reloadView(forId: string | null = selectedId) {
		if (!forId) {
			view = null;
			return;
		}
		const ticket = viewLatest.next();
		viewLoading = true;
		viewError = null;
		try {
			const v = await api().getAuthoringSession(forId);
			if (viewLatest.stale(ticket)) return;
			view = v;
		} catch (e) {
			if (viewLatest.stale(ticket)) return;
			viewError = errText(e);
		} finally {
			if (!viewLatest.stale(ticket)) viewLoading = false;
		}
	}

	async function selectSession(id: string) {
		selectedId = id;
		view = null;
		viewError = null;
		answers = {};
		chips = [];
		uploadNotice = '';
		await reloadView(id);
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
		const mine: UploadChip[] = [];
		for (const file of picked) {
			chips.push({ key: crypto.randomUUID(), name: file.name, state: 'uploading' });
			mine.push(chips[chips.length - 1]!);
		}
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
			if (r.artifacts.some((a) => a.state === 'queued')) uploadNotice = QUEUED_NOTICE;
			if (selectedId === id) await reloadView(id);
		} catch (err) {
			const msg = errText(err);
			for (const chip of mine) {
				chip.state = 'error';
				chip.error = msg;
			}
			toast(`Not uploaded: ${msg}`, 'err');
			// a mid-batch failure may still have stored earlier files: show what the server has
			if (selectedId === id) await reloadView(id);
		}
	}

	function dropChip(key: string) {
		chips = chips.filter((c) => c.key !== key);
	}

	async function sendMessage(e?: SubmitEvent) {
		e?.preventDefault();
		const id = selectedId;
		if (!id || !view || !canSend) return;
		const text = draft.trim();
		const attachments = readyIds;
		sending = true;
		const box: { v: SendAuthoringMessageResponse | null } = { v: null };
		const ok = await guard(
			async () => {
				box.v = await api().sendAuthoringMessage(id, { text, attachments, stream: false });
			},
			'Message sent.',
			'Not sent',
		);
		if (ok) {
			if (box.v) {
				view = box.v.session;
				draft = '';
				chips = [];
				uploadNotice = '';
			} else if (selectedId === id) {
				await reloadView(id);
			}
			void sessions.refresh();
		}
		sending = false;
	}

	async function answerQuestion(q: AuthoringQuestion, waive: boolean) {
		const id = selectedId;
		if (!id || !canAdmin || busyQuestion) return;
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
		if (ok) {
			answers[q.id] = '';
			if (selectedId === id) await reloadView(id);
		}
		busyQuestion = null;
	}

	async function pickCandidate(c: AuthoringCandidate, key: string) {
		const id = selectedId;
		if (!id || !canAdmin || picking !== null) return;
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
			if (selectedId === id) view = box.v.session;
			void sessions.refresh();
		}
		picking = null;
	}

	async function acceptProposal(p: AuthoringProposal) {
		const id = selectedId;
		if (!id || !canAdmin || busyProposal) return;
		busyProposal = p.id;
		const ok = await guard(() => api().acceptAuthoringProposal(p.id), 'Proposal accepted.', 'Not accepted');
		if (ok) {
			if (selectedId === id) await reloadView(id);
			void sessions.refresh();
		}
		busyProposal = null;
	}

	async function analysePortfolio() {
		if (!canAdmin || analysing) return;
		analysing = true;
		recError = null;
		const box: { v: AuthoringPortfolioResponse | null } = { v: null };
		const out = await guardOutcome(
			async () => {
				box.v = await api().analyseAuthoringPortfolio();
			},
			'Portfolio analysed (read-only).',
			'Analysis failed',
		);
		if (out.kind === 'ok') recs = box.v?.recommendations ?? [];
		else recError = errText(out.error);
		analysing = false;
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
	<Callout kind="info" title="Read only">
		<span>
			You can read the sessions, transcripts, questions and proposals. {writeHint('tenant_admin')} to create sessions,
			send messages, upload files or accept proposals.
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
			<Callout kind="err" title="Could not load the session">
				<span>
					{viewError}
					<button class="btn sm" type="button" onclick={() => void reloadView(selectedId)}>
						Try again
					</button>
				</span>
			</Callout>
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
					<Chip text={scopeLabel(scope)} variant={scope === 'review' ? 'work' : 'accent'} />
					{#if openCount > 0}
						<Chip text={`${openCount} open question${openCount === 1 ? '' : 's'}`} variant="warn" />
					{:else if isComplete}
						<Chip text="complete" variant="ok" />
					{:else}
						<Chip text="no proposal yet" variant="muted" />
					{/if}
					{#if viewLoading}<span class="muted small">Refreshing…</span>{/if}
				{/snippet}

				<div class="transcript" bind:this={feedEl} data-testid="authoring-transcript">
					{#if turns.length === 0}
						<div class="empty">
							No messages yet. Describe the business and upload the documents you already have.
						</div>
					{:else}
						{#each turns as t (t.id)}
							{@const mine = t.role === 'admin'}
							<article class="turn" class:mine data-role={t.role}>
								<header>
									<strong>{mine ? 'You' : 'Assistant'}</strong>
									<time datetime={t.created_at}>{when(t.created_at)}</time>
									{#if t.provider || t.model}
										<span class="muted mono">{[t.provider, t.model].filter(Boolean).join(' · ')}</span>
									{/if}
								</header>
								<Markdown text={t.text} />
								{#if t.attachments.length}
									<div class="tmeta muted small">
										Attached: {t.attachments.length}
										file{t.attachments.length === 1 ? '' : 's'}
									</div>
								{/if}
							</article>
						{/each}
					{/if}
				</div>

				{#if candidates.length}
					<section class="candidates" data-testid="authoring-candidates">
						<h3 class="sub-h">Classification candidates</h3>
						<ul class="list-plain">
							{#each candidates as c, ci (`${c.industry}/${c.department}/${ci}`)}
								{@const ck = `${c.industry}/${c.department}/${ci}`}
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
										<button
											class="btn sm primary use-cand"
											type="button"
											aria-label={`Use candidate ${c.industry} / ${c.department}`}
											disabled={!canAdmin || picking !== null || sending}
											title={adminHint}
											onclick={() => void pickCandidate(c, ck)}
										>
											{picking === ck ? 'Drafting…' : 'Use this candidate'}
										</button>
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
													title="Audio/video waits for an OCR/vision/transcribe slot"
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
										aria-label={`Remove ${c.name} from the next message`}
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
										<div class="q-answer">
											<label class="field">
												<span class="label">Answer</span>
												<input
													class="input"
													type="text"
													aria-label={`Answer ${q.field || 'question'}: ${q.prompt}`}
													value={answers[q.id] ?? ''}
													disabled={!canAdmin || busyQuestion === q.id}
													placeholder="Your answer"
													oninput={(e) => (answers[q.id] = e.currentTarget.value)}
												/>
											</label>
											<div class="row">
												<button
													class="btn sm primary"
													type="button"
													disabled={!canAdmin || busyQuestion === q.id || !(answers[q.id] ?? '').trim()}
													title={adminHint}
													onclick={() => void answerQuestion(q, false)}
												>
													{busyQuestion === q.id ? 'Saving…' : 'Answer'}
												</button>
												<button
													class="btn sm"
													type="button"
													disabled={!canAdmin || busyQuestion === q.id}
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
					sub="Suggested configurations and the provenance of every field. Accepting writes through the ordinary handler."
				>
					{#if proposals.length === 0}
						<div class="empty">No proposals yet.</div>
					{:else}
						<ul class="list-plain" data-testid="authoring-proposals">
							{#each proposals as p (p.id)}
								{@const sug = suggestionsOf(p.payload)}
								{@const wa = waivedIdsOf(p.payload, p)}
								{@const sel = selectionOf(p.payload)}
								{@const target = proposalTarget(p)}
								{@const detail = proposalDetail(p)}
								{@const openQ = p.open_question_ids ?? []}
								{@const acceptable =
									p.kind === 'create_job' || p.kind === 'selection' || p.kind === 'knowledge_kind'}
								<li class="prop">
									<div class="prop-head">
										<Chip text={proposalKindLabel(p.kind)} variant="accent" title={p.kind} />
										<Chip text={p.state} variant={proposalVariant(p.state)} />
										{#if p.state === 'open' && acceptable}
											<button
												class="btn sm primary accept"
												type="button"
												disabled={!canAdmin || busyProposal !== null || openQ.length > 0}
												title={openQ.length
													? 'Answer or waive the open blocking questions first.'
													: adminHint}
												onclick={() => void acceptProposal(p)}
											>
												{busyProposal === p.id ? 'Accepting…' : 'Accept'}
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
				<Callout kind="err" title="Analysis failed">
					<span>{recError}</span>
				</Callout>
			{/if}
			{#if recs === null}
				<div class="empty">
					Run the analysis to see split or combine recommendations for the tenant's jobs.
				</div>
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

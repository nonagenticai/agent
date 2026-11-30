<script lang="ts">
	// F-05: the onboarding capability questionnaire on the workspace home. Shown until the tenant marks it complete;
	// the data answers are the early readiness flag. Any member reads it; tenant_admin saves it.
	import { onMount } from 'svelte';
	import { api, guard } from '$lib/app.svelte';
	import { session } from '$lib/auth/session.svelte';
	import { writeAttrs } from '$lib/auth/roles';
	import { Resource } from '$lib/load.svelte';
	import type { OnboardingQuestionnaire } from '$lib/api/types/tenant';
	import Card from '$lib/ui/Card.svelte';
	import Chip from '$lib/ui/Chip.svelte';
	import Drawer from '$lib/ui/Drawer.svelte';
	import {
		ONBOARDING_GROUPS,
		STATUS_LABEL,
		isAnswered,
		summariseOnboarding,
		type OnboardingAnswers,
		type OnboardingStatus,
	} from '$lib/tenant/onboarding';

	const res = new Resource<OnboardingQuestionnaire>(
		() => api().onboarding(),
		() => false,
	);
	onMount(() => void res.refresh());

	const canWrite = $derived(writeAttrs(session, 'tenant_admin').disabled === false);
	const stored = $derived((res.value.state === 'ok' ? res.value.data : null) ?? null);
	const answers = $derived((stored?.answers ?? {}) as OnboardingAnswers);
	const summary = $derived(summariseOnboarding(answers));
	const complete = $derived(!!stored?.completed_at);

	let open = $state(false);
	let draft = $state<OnboardingAnswers>({});
	let busy = $state(false);

	function start() {
		draft = structuredClone(answers);
		open = true;
	}
	function set(group: string, question: string, status: OnboardingStatus) {
		draft = {
			...draft,
			[group]: { ...(draft[group] ?? {}), [question]: { ...(draft[group]?.[question] ?? {}), status } },
		};
	}
	function note(group: string, question: string, text: string) {
		draft = {
			...draft,
			[group]: {
				...(draft[group] ?? {}),
				[question]: { ...(draft[group]?.[question] ?? {}), note: text },
			},
		};
	}
	async function save(markComplete: boolean) {
		busy = true;
		const ok = await guard(
			() => api().saveOnboarding({ answers: draft, completed: markComplete }),
			markComplete ? 'Capability check saved and marked complete.' : 'Capability check saved.',
			'Not saved',
		);
		busy = false;
		if (ok) {
			open = false;
			await res.refresh();
		}
	}
</script>

<Card
	title="Onboarding readiness"
	sub={complete
		? 'Your capability check is complete — review it any time.'
		: 'Four short groups; the data answers flag how soon an agent can resolve customers on its own.'}
>
	{#snippet actions()}
		<button class="btn sm" {...writeAttrs(session, 'tenant_admin')} disabled={busy} onclick={start}>
			{complete ? 'Review' : 'Start the check'}
		</button>
	{/snippet}
	<div class="chips" data-testid="onboarding-card">
		{#if complete}
			<Chip text="complete" variant="ok" />
		{:else}
			<Chip text={`${summary.answered}/${summary.total} data questions answered`} variant="muted" />
		{/if}
		<Chip
			text={summary.flagged ? 'Data readiness needs attention' : 'Data readiness looks good'}
			variant={summary.flagged ? 'warn' : 'ok'}
		/>
	</div>
	{#if !complete && summary.flagged}
		<p class="muted small">
			An agent answers from your own records. Until the data answers are “Ready”, it may have to ask a
			customer for something the platform should already know.
		</p>
	{/if}
</Card>

<Drawer bind:open title="Onboarding readiness" wide>
	{#snippet sub()}<span>
			Optional. {canWrite ? 'Answers save to this tenant.' : 'Only a tenant admin can save answers.'}
		</span>{/snippet}
	<form
		class="stack"
		onsubmit={(e) => {
			e.preventDefault();
			void save(true);
		}}
	>
		{#each ONBOARDING_GROUPS as g (g.key)}
			<section class="ob-group">
				<h3>{g.label}</h3>
				{#each g.questions as q (q.key)}
					<div class="ob-q">
						<p>
							{q.label}{#if q.hint}<span class="muted small"> — {q.hint}</span>{/if}
						</p>
						<div class="chips" role="radiogroup" aria-label={q.label}>
							{#each ['ready', 'partial', 'missing'] as s (s)}
								<label class="ob-choice" class:on={draft[g.key]?.[q.key]?.status === s}>
									<input
										type="radio"
										name={`${g.key}.${q.key}`}
										value={s}
										checked={draft[g.key]?.[q.key]?.status === s}
										onchange={() => set(g.key, q.key, s as OnboardingStatus)}
									/>
									{STATUS_LABEL[s as OnboardingStatus]}
								</label>
							{/each}
						</div>
						<input
							class="ob-note"
							placeholder="Note (optional)"
							value={draft[g.key]?.[q.key]?.note ?? ''}
							oninput={(e) => note(g.key, q.key, (e.currentTarget as HTMLInputElement).value)}
						/>
					</div>
				{/each}
			</section>
		{/each}
		<div class="ob-actions">
			<button class="btn" type="button" disabled={busy || !canWrite} onclick={() => void save(false)}>
				Save draft
			</button>
			<button
				class="btn primary"
				type="submit"
				{...writeAttrs(session, 'tenant_admin')}
				disabled={busy || !isAnswered(draft)}
			>
				Mark complete
			</button>
		</div>
	</form>
</Drawer>

<style>
	.ob-group {
		display: grid;
		gap: 10px;
		padding: 12px 0;
		border-top: 1px solid var(--line);
	}
	.ob-group:first-of-type {
		border-top: 0;
	}
	.ob-group h3 {
		margin: 0;
		font-size: 13px;
	}
	.ob-q {
		display: grid;
		gap: 6px;
	}
	.ob-q p {
		margin: 0;
		font-size: 13px;
	}
	.ob-choice {
		display: inline-flex;
		align-items: center;
		gap: 4px;
		padding: 4px 10px;
		border: 1px solid var(--line);
		border-radius: 999px;
		cursor: pointer;
		font-size: 12px;
	}
	.ob-choice.on {
		border-color: var(--accent);
		background: color-mix(in srgb, var(--accent) 12%, transparent);
	}
	.ob-choice input {
		position: absolute;
		opacity: 0;
		pointer-events: none;
	}
	.ob-note {
		border: 1px solid var(--line);
		border-radius: 6px;
		padding: 6px 8px;
		font: inherit;
		font-size: 12px;
		background: var(--panel);
		color: var(--ink);
	}
	.ob-actions {
		display: flex;
		gap: 8px;
		justify-content: flex-end;
		padding-top: 8px;
		border-top: 1px solid var(--line);
	}
</style>

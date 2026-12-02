<script lang="ts">
	// J26 Tasks: the staff inbox of long-running MCP work the agent started. The inbox is read again every few
	// seconds while the page is visible — an empty inbox included, so a task starting later is still noticed — and
	// Refresh reads it at once. Staff answer a task's questions and cancel tasks; the agent never answers.
	import { onDestroy } from 'svelte';
	import { page } from '$app/state';
	import { api } from '$lib/app.svelte';
	import { setQuery } from '$lib/query';
	import { session } from '$lib/auth/session.svelte';
	import { ApiError } from '$lib/api/errors';
	import { TASKS_POLL_MS, canAnswerTasks } from '$lib/mcp-tasks/tasks';
	import type { McpTaskView } from '$lib/api/types/mcp-tasks';
	import PageHead from '$lib/ui/PageHead.svelte';
	import Card from '$lib/ui/Card.svelte';
	import Callout from '$lib/ui/Callout.svelte';
	import Unavailable from '$lib/ui/Unavailable.svelte';
	import TaskCard from './TaskCard.svelte';

	const canWrite = $derived(canAnswerTasks(session));

	// The filter lives in the URL (C4-3): a reload keeps it and a link can point at one view.
	const view = $derived<'open' | 'all'>(page.url.searchParams.get('view') === 'all' ? 'all' : 'open');
	let tasks = $state<McpTaskView[]>([]);
	let phase = $state<'loading' | 'ok' | 'unavailable'>('loading');
	let loadError = $state('');
	let pollErr = $state('');
	let failures = 0;
	let gen = 0;
	let timer: ReturnType<typeof setTimeout> | undefined;

	const visible = () => typeof document === 'undefined' || document.visibilityState === 'visible';

	function schedule(g: number, delay: number) {
		clearTimeout(timer);
		timer = setTimeout(() => {
			// Hidden tab: skip the read, look again later.
			if (!visible()) schedule(g, TASKS_POLL_MS);
			else void read(g);
		}, delay);
	}

	async function read(g: number) {
		let items: McpTaskView[];
		try {
			items = (await api().mcpTasks(view === 'open')).tasks;
		} catch (e) {
			if (g !== gen) return;
			const msg = e instanceof Error ? e.message : String(e);
			if (phase !== 'ok') {
				loadError = msg;
				phase = 'unavailable';
				return;
			}
			failures += 1;
			if (e instanceof ApiError && (e.status === 401 || e.status === 403 || e.status === 404)) {
				pollErr = msg;
			} else if (failures >= 5) {
				pollErr = `Stopped refreshing after ${failures} failed reads: ${msg}`;
			} else schedule(g, TASKS_POLL_MS * 2 ** (failures - 1));
			return;
		}
		if (g !== gen) return;
		failures = 0;
		pollErr = '';
		tasks = items;
		phase = 'ok';
		// QU-02: poll on the page's own cadence whether or not a non-terminal task exists — an empty inbox must
		// notice a task that starts later.
		schedule(g, TASKS_POLL_MS);
	}

	function reload() {
		clearTimeout(timer);
		const g = ++gen;
		failures = 0;
		void read(g);
	}

	$effect(() => {
		void view;
		reload();
		return () => {
			gen += 1;
			clearTimeout(timer);
		};
	});
	onDestroy(() => {
		gen += 1;
		clearTimeout(timer);
	});
</script>

<PageHead
	id="J26"
	sub="Long-running work the agent started. When a task needs a decision, a person answers here; the agent never answers."
/>

{#if !canWrite}
	<Callout kind="info" title="Read only">
		Answering or cancelling a task needs a staff role in this job.
	</Callout>
{/if}
{#if pollErr}
	<Callout kind="err" title="Not refreshing">
		{pollErr} <button class="btn" type="button" onclick={reload}>Retry</button>
	</Callout>
{/if}

<Card title="Tasks" cls="flush">
	{#snippet actions()}
		<label class="field">
			<span class="label">Show</span>
			<select
				class="input"
				value={view}
				onchange={(e) =>
					void setQuery({ view: (e.currentTarget as HTMLSelectElement).value === 'all' ? 'all' : '' })}
				aria-label="Task filter"
			>
				<option value="open">Open</option>
				<option value="all">All</option>
			</select>
		</label>
		<button class="btn" type="button" onclick={reload}>Refresh</button>
	{/snippet}
	{#if phase === 'loading'}
		<p class="muted">Loading…</p>
	{:else if phase === 'unavailable'}
		<Unavailable reason={loadError} retry={reload} />
	{:else if tasks.length === 0}
		<div class="empty" data-testid="tasks-empty">
			{#if view === 'open'}
				No open tasks. A task appears here only while the agent is waiting for a person; answered and
				cancelled ones are under <a href={`${page.url.pathname}?view=all`}>Show: All</a>.
			{:else}
				No tasks yet in this job: the agent has not started any long-running MCP work (a task with questions
				for staff) in the retained window.
			{/if}
		</div>
	{:else}
		{#each tasks as t (t.task_id)}
			<TaskCard task={t} {canWrite} onrefresh={reload} />
		{/each}
	{/if}
</Card>

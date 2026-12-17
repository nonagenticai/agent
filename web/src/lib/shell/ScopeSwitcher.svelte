<script lang="ts">
	// Top of the sidebar: which Workspace and which Agent you are working in. The workspace name goes to Workspace home;
	// a super admin also gets a "Change" button (the tenant picker). The Agent switcher keeps the same page on another
	// agent, and is hidden for a workspace with no agents.
	import { goto } from '$app/navigation';
	import { page } from '$app/state';
	import { app, selectJob } from '$lib/app.svelte';
	import { session } from '$lib/auth/session.svelte';
	import { ALL_JOBS, JOBS_HREF, hasJobContext, jobPath, scopeSwitcherValue, switchJobPath } from '$lib/scope';
	import { scopeForRoute } from '$lib/pages';
	import Select from '$lib/ui/Select.svelte';
	import { L } from '$lib/ui/labels';

	let {
		tenantLabel,
		onpickworkspace,
		onnavigate,
	}: { tenantLabel: string; onpickworkspace: () => void; onnavigate?: () => void } = $props();

	const inAgent = $derived(scopeForRoute(page.route.id) === 'agent');
	// A workspace route whose job-dependent block reads app.job shows the active job here rather than "All jobs".
	const jobContext = $derived(inAgent || hasJobContext(page.route.id));
	const value = $derived(scopeSwitcherValue(jobContext, app.job, app.jobs));

	function choose(key: string) {
		onnavigate?.();
		if (key === ALL_JOBS) {
			void goto(JOBS_HREF);
			return;
		}
		const target = switchJobPath(page.url.pathname, key);
		if (target) {
			void goto(target);
			return;
		}
		selectJob(key);
		// A job-context workspace page reads app.job and remounts in place (root layout keyed on the job); a plain
		// workspace route has no job page, so choosing an agent opens its home.
		if (jobContext && !inAgent) return;
		void goto(jobPath(key));
	}
</script>

<div class="scope" data-testid="scope-switcher">
	<div class="scope-row">
		<span class="scope-k" id="scope-ws">{L.tenant}</span>
		<div class="ws">
			<a href="/admin" class="ws-name" aria-labelledby="scope-ws ws-name-text" onclick={() => onnavigate?.()}>
				<span id="ws-name-text">{tenantLabel}</span>
			</a>
			{#if session.superAdmin}
				<button
					class="ws-change"
					type="button"
					data-testid="tenant-button"
					title="The workspace every page acts in"
					onclick={() => onpickworkspace()}
				>
					Change
				</button>
			{/if}
		</div>
	</div>
	{#if app.jobs.length}
		<label class="scope-row">
			<span class="scope-k">{L.job}</span>
			<Select
				class="input agent-pick"
				ariaLabel={L.job}
				testid="agent-switcher"
				options={[ALL_JOBS, ...app.jobs.map((j) => j.key)]}
				labelOf={(k) =>
					k === ALL_JOBS ? `All ${L.jobs.toLowerCase()}` : (app.jobs.find((j) => j.key === k)?.label ?? k)}
				{value}
				onchange={(v) => choose(v)}
			/>
		</label>
	{/if}
</div>

<style>
	.scope {
		display: grid;
		gap: 8px;
		padding: 0 10px 10px;
		border-bottom: 1px solid var(--sb-hi, var(--side-hi));
		margin-bottom: 4px;
	}
	.scope-row {
		display: grid;
		gap: 3px;
		min-width: 0;
	}
	.scope-k {
		font: 600 10.5px/1 var(--cond);
		letter-spacing: 0.1em;
		text-transform: uppercase;
		color: var(--sb-muted, var(--side-muted));
		padding: 0 2px;
	}
	.ws {
		display: flex;
		align-items: center;
		gap: 6px;
		min-width: 0;
	}
	.ws-name {
		flex: 1;
		min-width: 0;
		padding: 6px 8px;
		border-radius: 6px;
		background: var(--sb-hi, var(--side-hi));
		color: var(--sb-strong, #fff);
		text-decoration: none;
		font-weight: 600;
		font-size: 13.5px;
		overflow: hidden;
		text-overflow: ellipsis;
		white-space: nowrap;
	}
	.ws-change {
		flex: none;
		border: 0;
		background: none;
		padding: 4px 6px;
		border-radius: 4px;
		color: var(--sb-fg, var(--side-fg));
		font: inherit;
		font-size: 12.5px;
		text-decoration: underline;
		cursor: pointer;
	}
	/* Global: the class is passed to the shared Select, whose <input> lives outside this component's CSS scope. */
	:global(.agent-pick) {
		width: 100%;
		background: var(--sb-hi, var(--side-hi));
		color: var(--sb-fg, var(--side-fg));
		border-color: transparent;
	}
</style>

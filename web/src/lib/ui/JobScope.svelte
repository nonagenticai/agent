<script lang="ts">
	// Explicit job context for a workspace page whose job-dependent block reads `app.job`. Workspace navigation says
	// "All jobs" (the tenant-wide scope), so without this the block silently shows whichever job was last opened in
	// Agent scope. With 0 jobs it says "Choose an agent/job" and links to Jobs instead of calling `/api/jobs//…`.
	import { app, selectJob } from '$lib/app.svelte';
	import { JOBS_HREF, jobScope } from '$lib/scope';
	import Select from './Select.svelte';
	import { L } from './labels';

	let {
		label = L.job,
		onchange,
	}: {
		label?: string;
		onchange?: (key: string) => void;
	} = $props();

	const scope = $derived(jobScope(app.jobs, app.job));

	function choose(key: string) {
		selectJob(key);
		onchange?.(key);
	}
</script>

{#if scope.empty}
	<span class="job-scope-empty" data-testid="job-scope-empty">
		Choose an agent/job — <a href={JOBS_HREF}>Open Jobs</a>
	</span>
{:else if scope.options.length === 1}
	<span class="job-scope-single" data-testid="job-scope-active">
		<span class="label">{label}</span>
		<b>{scope.label}</b>
	</span>
{:else}
	<label class="job-scope">
		<span class="label">{label}</span>
		<Select
			class="input job-scope-pick"
			ariaLabel={label}
			testid="job-scope-picker"
			options={scope.options}
			labelOf={(key) => app.jobs.find((j) => j.key === key)?.label ?? key}
			value={scope.value}
			onchange={choose}
		/>
	</label>
{/if}

<style>
	.job-scope,
	.job-scope-single,
	.job-scope-empty {
		display: inline-flex;
		align-items: center;
		gap: 8px;
		font-size: 13px;
		min-width: 0;
	}
	.job-scope {
		display: inline-grid;
		gap: 4px;
		justify-items: start;
	}
	:global(.job-scope-pick) {
		min-width: 180px;
	}
	.job-scope-empty {
		color: var(--muted);
	}
</style>

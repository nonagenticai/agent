<script lang="ts">
	// Reason, channel and priority filters of the inbox, in one popover. Options come from the reasons and channels
	// the inbox has seen; "Any" clears a filter.
	import { CHANNEL_LABEL } from '$lib/conversations/labels';
	import { ITEM_PRIORITIES } from '$lib/journey/J21Handover';
	import Select from '$lib/ui/Select.svelte';
	import type { Filters } from '$lib/support/inbox.svelte';

	let {
		filters,
		reasons,
		channels,
		onChange,
	}: {
		filters: Filters;
		reasons: string[];
		channels: string[];
		onChange: (f: Filters) => void;
	} = $props();

	let open = $state(false);
	const active = $derived([filters.reason, filters.channel, filters.priority].filter((x) => !!x).length);
	const label = (c: string) => (CHANNEL_LABEL as Record<string, string>)[c] ?? c;
	const set = (k: keyof Filters, v: string) => onChange({ ...filters, [k]: v || undefined });
</script>

<div class="fp">
	<button
		class="btn sm"
		type="button"
		aria-expanded={open}
		aria-haspopup="true"
		onclick={() => (open = !open)}
	>
		Filters{active ? ` · ${active}` : ''}
	</button>
	{#if open}
		<div class="pop" role="group" aria-label="Inbox filters">
			<label>
				Reason
				<!-- the empty value is the "Any" choice: it clears the reason -->
				<Select
					options={['', ...reasons]}
					labelOf={(r) => (r === '' ? 'Any' : r)}
					value={filters.reason ?? ''}
					onchange={(v) => set('reason', v)}
				/>
			</label>
			<label>
				Channel
				<Select
					options={['', ...channels]}
					labelOf={(c) => (c === '' ? 'Any' : label(c))}
					value={filters.channel ?? ''}
					onchange={(v) => set('channel', v)}
				/>
			</label>
			<label>
				Priority
				<Select
					options={['', ...ITEM_PRIORITIES]}
					labelOf={(p) => (p === '' ? 'Any' : p[0]!.toUpperCase() + p.slice(1))}
					value={filters.priority ?? ''}
					onchange={(v) => set('priority', v)}
				/>
			</label>
			<div class="row">
				<button class="btn sm" type="button" disabled={!active} onclick={() => onChange({})}>Clear</button>
				<button class="btn sm" type="button" onclick={() => (open = false)}>Done</button>
			</div>
		</div>
	{/if}
</div>

<style>
	.fp {
		position: relative;
	}
	.pop {
		position: absolute;
		right: 0;
		top: calc(100% + 4px);
		z-index: 10;
		display: grid;
		gap: 8px;
		min-width: 220px;
		padding: 10px;
		border: 1px solid var(--line);
		border-radius: 8px;
		background: var(--panel);
		box-shadow: 0 6px 24px rgb(0 0 0 / 0.14);
	}
	label {
		display: grid;
		gap: 3px;
		font-size: 12px;
		color: var(--muted);
	}
	.row {
		display: flex;
		justify-content: flex-end;
		gap: 6px;
	}
</style>

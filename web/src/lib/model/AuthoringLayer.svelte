<script lang="ts">
	import { onMount } from 'svelte';
	import { api, guard } from '$lib/app.svelte';
	import { Resource } from '$lib/load.svelte';
	import LoadState from '$lib/ui/LoadState.svelte';
	import Select from '$lib/ui/Select.svelte';
	import type { TemplateCatalog } from '$lib/api/types/model';

	let { value = $bindable(''), disabled = false }: { value?: string; disabled?: boolean } = $props();
	const res = new Resource<TemplateCatalog>(
		() => api().templateCatalog(),
		() => false,
	);
	let busy = $state(false);
	onMount(() => res.refresh());
	async function createBase() {
		busy = true;
		if (await guard(() => api().createLayer({ scope: 'base', label: 'Base' }), 'Base layer created.')) {
			await res.refresh();
			value = 'base';
		}
		busy = false;
	}
</script>

<LoadState resource={res}>
	{#snippet children(c)}
		<div class="field">
			<label for="authoring-layer">Template layer</label>
			<!-- the empty value shows nothing; it used to read “Choose a layer” -->
			<Select
				id="authoring-layer"
				class="input"
				options={c.layers.map((l) => l.layer_key)}
				labelOf={(k) => {
					const l = c.layers.find((x) => x.layer_key === k);
					return l ? `${l.label} · ${l.layer_key}` : k;
				}}
				bind:value
				required
				{disabled}
			/>
			{#if !c.layers.some((l) => l.layer_key === 'base')}
				<button class="btn" type="button" disabled={disabled || busy} onclick={createBase}>
					{busy ? 'Creating…' : 'Create base layer'}
				</button>
			{/if}
			<p class="muted">
				Tag this layer in <a href="/platform/templates">Templates</a> when its changes are ready.
			</p>
		</div>
	{/snippet}
</LoadState>

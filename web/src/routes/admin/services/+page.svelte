<script lang="ts">
	// T6 Services (tenant services contract v1): every canonical service is BYO. Four groups in catalogue order:
	// LLM tiers, Decision model, Models, Data plane (strata_rag / strata_ingest last). A missing model row is
	// `unconfigured`; a missing strata row is `standard_dependency` and its override is optional. Tokens are
	// write-only: reads expose `token_present` and no response is ever rendered as a token.
	import { onMount } from 'svelte';
	import { api } from '$lib/app.svelte';
	import { session } from '$lib/auth/session.svelte';
	import { canWrite as canWriteFor, writeHint } from '$lib/auth/roles';
	import { Resource } from '$lib/load.svelte';
	import type { ServiceListOut } from '$lib/api/types/services';
	import { SERVICE_GROUPS, SERVICE_SPEC_BY_KEY } from '$lib/services/catalogue';
	import PageHead from '$lib/ui/PageHead.svelte';
	import LoadState from '$lib/ui/LoadState.svelte';
	import Card from '$lib/ui/Card.svelte';
	import ServiceRow from './ServiceRow.svelte';
	import { viewFor } from './logic';

	const res = new Resource<ServiceListOut>(
		() => api().servicesList(),
		() => false,
	);
	onMount(() => void res.refresh());
	const canWrite = $derived(canWriteFor(session, 'tenant_admin'));
	const refresh = () => void res.refresh();
</script>

<PageHead
	id="T6"
	sub="Every service is bring-your-own: choose the provider, format, destination URL, model and token. A model service stays unconfigured until you save it; strata overrides are optional. Tokens are write-only."
	help="The catalogue is docs/contracts/tenant-services/v1/catalogue.json. Blank token on Save keeps the stored token; Clear deletes the registration (strata returns to its standard dependency). Test probes the current values as draft overrides and stores nothing."
/>

{#if !canWrite}
	<p class="note" data-testid="services-read-only">{writeHint('tenant_admin')} to change services.</p>
{/if}

<LoadState resource={res} loading="Loading services…">
	{#snippet children(list)}
		<div class="stack" data-testid="services-page">
			{#each SERVICE_GROUPS as group (group.id)}
				<Card title={group.label}>
					<div class="svc-rows" data-testid={`service-group-${group.id}`} data-group={group.id}>
						{#each group.keys as key (key)}
							{@const spec = SERVICE_SPEC_BY_KEY[key]}
							{@const view = viewFor(list.services, spec)}
							<ServiceRow {spec} {view} {canWrite} onchange={refresh} />
						{/each}
					</div>
				</Card>
			{/each}
		</div>
	{/snippet}
</LoadState>

<style>
	.svc-rows {
		display: grid;
		gap: 10px;
	}
</style>

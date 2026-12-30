<script lang="ts">
	// T7 model card: which models strata_rag searches with for THIS tenant. The embedding and rerank models are the
	// provider + model bound to the tenant's embed / rerank slots, else the platform's models strata serves it. Read
	// here; changed on Services for the embedding / reranker model services.
	import { onMount } from 'svelte';
	import { api } from '$lib/app.svelte';
	import { Resource } from '$lib/load.svelte';
	import type { ModelBinding, RetrievalModels } from '$lib/api/types/retrieval';
	import Card from '$lib/ui/Card.svelte';
	import KeyValues from '$lib/ui/KeyValues.svelte';
	import Unavailable from '$lib/ui/Unavailable.svelte';

	const models = new Resource<RetrievalModels>(() => api().retrievalModels());
	onMount(() => void models.refresh());

	const KIND_LABEL: Record<string, string> = {
		openai_compatible: 'OpenAI-compatible',
		voyage: 'Voyage AI',
		cohere: 'Cohere',
		mistral_ocr: 'Mistral OCR',
		azure_document_intelligence: 'Azure Document Intelligence',
	};
	const kindLabel = (kind: string | null): string => (kind ? (KIND_LABEL[kind] ?? kind) : '');

	/** "mistral-embed · OpenAI-compatible · EU (Paris)", or why the slot does nothing. */
	const bound = (b: ModelBinding, extra: string | null): string =>
		!b.configured || !b.model
			? `Not bound: searches that need the ${b.slot} slot fail`
			: [b.model, kindLabel(b.kind), extra, b.region, b.platform ? 'not your own provider' : null]
					.filter(Boolean)
					.join(' · ');
</script>

<Card
	title="Search models"
	sub="The provider and model this tenant's embed and rerank slots are bound to. Change them on Services."
>
	{#if models.value.state === 'unavailable'}
		<Unavailable reason={models.value.reason} retry={models.retry} />
	{:else if models.value.state === 'ok' || models.value.state === 'empty'}
		{@const m = models.value.data}
		<div data-testid="t7-models">
			<KeyValues
				pairs={[
					['Embedding', bound(m.embedding, m.embedding.dimensions ? `${m.embedding.dimensions}-d` : null)],
					['Reranker', bound(m.reranker, `first ${m.reranker.candidates} candidates`)],
					['Chunking', `${m.chunking.target_tokens}-token passages, ${m.chunking.overlap_tokens} overlap`],
					[
						'Search defaults',
						`${m.query_defaults.mode} · ${m.query_defaults.top_k} results · beam ${m.query_defaults.beam} · min score ${m.query_defaults.min_score}`,
					],
				]}
			/>
		</div>
		<p class="note" data-testid="t7-models-note">
			{#if m.embedding.platform}
				No provider of your own is registered yet. Add your embedding and reranker endpoints on Services.
			{:else}
				Your own providers, with your tokens.
			{/if}
			Changing the embedding model re-embeds every document of this tenant: each job is rebuilt (re-embed, copy
			or re-ingest) and the change is accepted into that job's draft on
			<a href="/admin/knowledge/model-changes">Model changes</a>; a job changes model only when its change is
			published.
			<a href="/admin/services#embedding">Change on Services</a>
		</p>
	{:else}
		<p class="muted">Loading…</p>
	{/if}
</Card>

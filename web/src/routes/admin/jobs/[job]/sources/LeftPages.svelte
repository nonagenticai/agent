<script lang="ts">
	// The pages a crawl or sitemap run did not find again but left in the knowledge: a held-back large removal, or
	// pages strata_ingest could not be sure about. A knowledge manager picks the ones that are really gone; exactly
	// those are removed, never what a later crawl finds.
	import { api, guard } from '$lib/app.svelte';
	import { writeHint } from '$lib/auth/roles';
	import type { LeftPage, ReplaceReport, SourceRun } from '$lib/api/types/tenant';
	import { leftNotices, removedToast } from '$lib/tenant/sources';
	import { when } from '$lib/tenant/ui';
	import Callout from '$lib/ui/Callout.svelte';

	let {
		sourceId,
		run,
		pages,
		canWrite,
		onremoved,
	}: {
		sourceId: string;
		run: SourceRun;
		pages: LeftPage[];
		canWrite: boolean;
		onremoved: () => void;
	} = $props();

	let picked = $state<string[]>([]);
	let asking = $state(false);
	let busy = $state(false);
	// a reload may drop pages from the list: never send one that is not shown
	const chosen = $derived(pages.filter((p) => picked.includes(p.id)).map((p) => p.id));
	const all = $derived(chosen.length === pages.length);
	const notices = $derived(leftNotices(run.pages));
	const count = (n: number) => `${n} page${n === 1 ? '' : 's'}`;

	async function remove() {
		busy = true;
		const box: { report: ReplaceReport | null } = { report: null };
		const ok = await guard(
			async () => {
				box.report = await api().removeSourcePages(sourceId, run.id, chosen);
			},
			() => (box.report ? removedToast(box.report) : 'Pages removed.'),
			'Not removed',
		);
		busy = false;
		asking = false;
		if (ok) picked = [];
		// after a refusal too: the list may have changed
		onremoved();
	}
</script>

<section class="left" data-testid="left-pages">
	<h4>Pages not found again <span class="muted">({pages.length})</span></h4>
	{#each notices as n (n.title)}
		<Callout kind={n.kind} title={n.title}><span>{n.text}</span></Callout>
	{/each}
	<p class="muted">
		These pages are still in the knowledge and are still used in answers. A page can be missing because it was
		deleted, but also because the site did not answer. Open a page to check it before you remove it.
	</p>
	<label class="check">
		<input
			type="checkbox"
			checked={all}
			disabled={!canWrite || busy || asking}
			onchange={(e) => (picked = e.currentTarget.checked ? pages.map((p) => p.id) : [])}
		/> Select all
	</label>
	<ul>
		{#each pages as p (p.id)}
			<li>
				<label class="check">
					<input type="checkbox" value={p.id} bind:group={picked} disabled={!canWrite || busy || asking} />
					<span>{p.title}</span>
				</label>
				{#if /^https?:\/\//.test(p.source)}<a
						class="cell-sub mono"
						href={p.source}
						target="_blank"
						rel="noreferrer"
					>
						{p.source}
					</a>{:else}<span class="cell-sub mono">{p.source}</span>{/if}
				<span class="cell-sub">added {when(p.added_at)}</span>
			</li>
		{/each}
	</ul>
	{#if asking}
		<div class="callout err" role="alertdialog" aria-label="Remove pages">
			<strong>Remove {count(chosen.length)} from the knowledge?</strong>
			<span>
				The agent stops using them at once. A page that still exists comes back with the next re-sync.
			</span>
			<span>
				<button class="btn sm danger" type="button" disabled={busy} onclick={remove}>
					{busy ? 'Removing…' : `Remove ${count(chosen.length)}`}
				</button>
				<button class="btn sm" type="button" disabled={busy} onclick={() => (asking = false)}>
					Keep them
				</button>
			</span>
		</div>
	{:else}
		<div>
			<button
				class="btn danger"
				type="button"
				disabled={!canWrite || chosen.length === 0}
				title={canWrite ? undefined : writeHint('knowledge_manager')}
				onclick={() => (asking = true)}
			>
				{chosen.length ? `Remove ${count(chosen.length)}…` : 'Remove selected pages…'}
			</button>
		</div>
	{/if}
</section>

<style>
	.left {
		display: flex;
		flex-direction: column;
		gap: 8px;
		min-width: 0;
	}
	h4 {
		margin: 8px 0 0;
		font-size: 13.5px;
	}
	p {
		margin: 0;
	}
	ul {
		list-style: none;
		margin: 0;
		padding: 0;
		display: flex;
		flex-direction: column;
		gap: 8px;
		max-height: 420px;
		overflow-y: auto;
	}
	li {
		display: flex;
		flex-direction: column;
		gap: 2px;
		min-width: 0;
		overflow-wrap: anywhere;
	}
	.check {
		display: flex;
		gap: 6px;
		align-items: center;
	}
</style>

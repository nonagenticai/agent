<script lang="ts">
	// A chat message's text as the safe markdown subset of $lib/markdown: elements and text interpolation only
	// (no {@html}), so HTML in a message stays text. Links are https only and open in a new tab.
	import { parseMarkdown, type MdBlock, type MdInline } from '$lib/markdown';

	let { text, cls = '' }: { text: string; cls?: string } = $props();
	const blocks = $derived(parseMarkdown(text ?? ''));
</script>

{#snippet inline(
	nodes: MdInline[],
)}{#each nodes as n, i (i)}{#if n.t === 'text'}{n.v}{:else if n.t === 'strong'}<strong>
				{@render inline(n.c)}
			</strong>{:else if n.t === 'em'}<em>{@render inline(n.c)}</em>{:else if n.t === 'strike'}<del>
				{@render inline(n.c)}
			</del>{:else if n.t === 'code'}<code>{n.v}</code>{:else}<a
				href={n.href}
				target="_blank"
				rel="noopener noreferrer"
			>
				{@render inline(n.c)}
			</a>{/if}{/each}{/snippet}

{#snippet body(list: MdBlock[])}
	{#each list as b, i (i)}
		{#if b.t === 'p'}
			<p>
				{#each b.lines as l, j (j)}{#if j > 0}<br />{/if}{@render inline(l)}{/each}
			</p>
		{:else if b.t === 'heading'}
			{#if b.level === 1}
				<h1>{@render inline(b.c)}</h1>
			{:else if b.level === 2}
				<h2>{@render inline(b.c)}</h2>
			{:else if b.level === 3}
				<h3>{@render inline(b.c)}</h3>
			{:else}
				<h4>{@render inline(b.c)}</h4>
			{/if}
		{:else if b.t === 'ul'}
			<ul>
				{#each b.items as it, j (j)}<li>{@render inline(it)}</li>{/each}
			</ul>
		{:else if b.t === 'ol'}
			<ol start={b.start}>
				{#each b.items as it, j (j)}<li>{@render inline(it)}</li>{/each}
			</ol>
		{:else if b.t === 'code'}
			<pre><code class={b.lang ? `lang-${b.lang}` : undefined}>{b.text}</code></pre>
		{:else if b.t === 'quote'}
			<blockquote>{@render body(b.blocks)}</blockquote>
		{:else if b.t === 'hr'}
			<hr />
		{:else if b.t === 'table'}
			<div class="table-wrap">
				<table>
					<thead>
						<tr>
							{#each b.header as cell, c (c)}
								<th class={b.align[c] ? `al-${b.align[c]}` : undefined}>{@render inline(cell)}</th>
							{/each}
						</tr>
					</thead>
					{#if b.rows.length}
						<tbody>
							{#each b.rows as row, r (r)}
								<tr>
									{#each row as cell, c (c)}
										<td class={b.align[c] ? `al-${b.align[c]}` : undefined}>{@render inline(cell)}</td>
									{/each}
								</tr>
							{/each}
						</tbody>
					{/if}
				</table>
			</div>
		{/if}
	{/each}
{/snippet}

<div class="md {cls}">{@render body(blocks)}</div>

<style>
	.md :global(p),
	.md :global(ul),
	.md :global(ol),
	.md :global(blockquote),
	.md :global(pre),
	.md :global(.table-wrap) {
		margin: 0;
	}
	.md :global(* + p),
	.md :global(* + ul),
	.md :global(* + ol),
	.md :global(* + blockquote),
	.md :global(* + pre),
	.md :global(* + .table-wrap) {
		margin-top: 0.4em;
	}
	.md :global(ul),
	.md :global(ol) {
		padding-left: 1.3em;
	}
	.md :global(li + li) {
		margin-top: 0.2em;
	}
	.md :global(code) {
		font-size: 0.92em;
		padding: 0 0.25em;
		border-radius: 4px;
		background: color-mix(in srgb, currentColor 10%, transparent);
	}
	.md :global(h1),
	.md :global(h2),
	.md :global(h3),
	.md :global(h4) {
		margin: 0.7em 0 0;
		line-height: 1.25;
		font-weight: 650;
	}
	.md :global(* + h1),
	.md :global(* + h2),
	.md :global(* + h3),
	.md :global(* + h4) {
		margin-top: 0.7em;
	}
	.md :global(h1) {
		font-size: 1.22em;
	}
	.md :global(h2) {
		font-size: 1.14em;
	}
	.md :global(h3) {
		font-size: 1.06em;
	}
	.md :global(h4) {
		font-size: 1em;
	}
	.md :global(pre) {
		padding: 0.5em 0.65em;
		border-radius: 6px;
		background: color-mix(in srgb, currentColor 8%, transparent);
		overflow-x: auto;
	}
	.md :global(pre code) {
		padding: 0;
		background: none;
		white-space: pre;
	}
	.md :global(blockquote) {
		padding: 0.1em 0 0.1em 0.65em;
		border-left: 3px solid color-mix(in srgb, currentColor 25%, transparent);
		opacity: 0.85;
	}
	.md :global(hr) {
		border: 0;
		border-top: 1px solid color-mix(in srgb, currentColor 20%, transparent);
		margin: 0.7em 0;
	}
	.md :global(.table-wrap) {
		overflow-x: auto;
	}
	.md :global(table) {
		border-collapse: collapse;
		font-size: 0.95em;
	}
	.md :global(th),
	.md :global(td) {
		border: 1px solid color-mix(in srgb, currentColor 20%, transparent);
		padding: 0.25em 0.5em;
		text-align: left;
		vertical-align: top;
	}
	.md :global(th) {
		background: color-mix(in srgb, currentColor 8%, transparent);
		font-weight: 600;
	}
	.md :global(.al-center) {
		text-align: center;
	}
	.md :global(.al-right) {
		text-align: right;
	}
</style>

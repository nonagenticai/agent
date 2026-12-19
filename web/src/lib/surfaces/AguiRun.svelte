<script lang="ts">
	// AG-UI run view (web presence): renders the reduced `AguiRunState` — the replayed A2UI surfaces through the
	// shared DOM-safe `SurfacePreview` renderer, the assistant text message(s), and a RUN_ERROR notice. Text is
	// rendered as Svelte text (never `{@html}`); surfaces are data, never markup.
	import SurfacePreview from './SurfacePreview.svelte';
	import { aguiSurfaces, type AguiRunState } from './agui';
	import type { SurfaceAction } from './render';

	let {
		state,
		onAction,
	}: {
		state: AguiRunState;
		onAction?: (action: SurfaceAction) => void;
	} = $props();

	const surfaces = $derived(aguiSurfaces(state));
	const messages = $derived(state.messages);
</script>

<section class="agui-run" data-testid="agui-run" data-status={state.status} aria-label="AG-UI run">
	{#if state.error}
		<div class="agui-error" role="alert" data-testid="agui-error">
			{state.error.message}
			{#if state.error.code}<code>{state.error.code}</code>{/if}
		</div>
	{/if}
	{#if surfaces.length}
		<div class="agui-surfaces" data-testid="agui-surfaces">
			{#each surfaces as surface (surface.surfaceId)}
				<SurfacePreview
					components={surface.components}
					data={surface.dataModel}
					surfaceId={surface.surfaceId}
					{onAction}
				/>
			{/each}
		</div>
	{/if}
	{#each messages as message (message.messageId)}
		<div class="agui-message" data-testid="agui-message" data-role={message.role}>
			<span class="agui-role">{message.role}</span>
			<p>{message.text}</p>
		</div>
	{/each}
</section>

<style>
	.agui-run {
		display: grid;
		gap: 10px;
		min-width: 0;
	}
	.agui-surfaces {
		display: grid;
		gap: 10px;
		min-width: 0;
	}
	.agui-message {
		display: grid;
		gap: 2px;
		border: 1px solid var(--line);
		border-radius: 8px;
		background: var(--panel);
		padding: 8px 12px;
		min-width: 0;
	}
	.agui-role {
		font-size: 11px;
		font-weight: 600;
		text-transform: uppercase;
		letter-spacing: 0.05em;
		color: var(--muted);
	}
	.agui-message p {
		margin: 0;
		overflow-wrap: anywhere;
		white-space: pre-wrap;
	}
	.agui-error {
		display: flex;
		flex-wrap: wrap;
		gap: 6px;
		align-items: baseline;
		border: 1px solid color-mix(in srgb, var(--err) 45%, transparent);
		background: color-mix(in srgb, var(--err) 8%, var(--panel));
		border-radius: 8px;
		padding: 8px 12px;
	}
	.agui-error code {
		font-size: 12px;
		color: var(--muted);
	}
</style>

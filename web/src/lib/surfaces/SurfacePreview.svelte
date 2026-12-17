<script lang="ts">
	// Live preview of a surface template. The rendering itself is `renderSurface` (render.ts), which mirrors the
	// public widget's Basic Catalog renderer: DOM nodes only, `@path` bindings resolved against `data`, literal
	// http(s) URLs, no innerHTML. The preview container is rebuilt whenever the components JSON or sample values
	// change; input components edit their own copy of the data model and expose it through `onDataChange` if needed.
	import { untrack } from 'svelte';
	import { renderSurface, type SurfaceAction } from './render';

	let {
		components,
		data = {},
		surfaceId = 'preview',
		onAction,
	}: {
		/** Components as an array (template authoring) or an id-keyed map (a live surface frame). */
		components: unknown[] | Record<string, unknown>;
		data?: Record<string, unknown>;
		surfaceId?: string;
		onAction?: (action: SurfaceAction) => void;
	} = $props();

	let host = $state<HTMLDivElement>();

	$effect(() => {
		const comps = components;
		const modelData = data;
		const sid = surfaceId;
		const mount = host;
		if (!mount) return;
		// A plain cloned object: the imperative renderer mutates bound inputs in place without fighting runes.
		let model: Record<string, unknown> = {};
		try {
			model = JSON.parse(JSON.stringify(modelData ?? {})) as Record<string, unknown>;
		} catch {
			model = {};
		}
		untrack(() => {
			renderSurface(document, mount, sid, comps, model, {
				onAction: (action) => onAction?.(action),
			});
		});
	});
</script>

<div
	class="surface-preview"
	bind:this={host}
	role="region"
	aria-label="Surface preview"
	data-testid="surface-template-preview"
></div>

<style>
	.surface-preview {
		display: block;
		min-width: 0;
		background: var(--bg);
		border: 1px dashed var(--line);
		border-radius: 8px;
		padding: 14px;
	}

	:global(.a2ui-surface) {
		display: block;
		min-width: 0;
		color: var(--fg);
	}

	:global(.a2ui-card) {
		background: var(--panel);
		border: 1px solid var(--line);
		border-radius: 10px;
		padding: 14px;
		display: block;
		min-width: 0;
	}

	:global(.a2ui-col) {
		display: flex;
		flex-direction: column;
		gap: 8px;
		min-width: 0;
	}

	:global(.a2ui-row) {
		display: flex;
		flex-direction: row;
		flex-wrap: wrap;
		align-items: center;
		gap: 8px;
		min-width: 0;
	}

	:global(.a2ui-row[data-justify='spaceBetween']) {
		justify-content: space-between;
	}
	:global(.a2ui-row[data-justify='center']) {
		justify-content: center;
	}
	:global(.a2ui-row[data-justify='end']) {
		justify-content: flex-end;
	}

	:global(.a2ui-text) {
		line-height: 1.45;
		overflow-wrap: anywhere;
	}

	:global(.a2ui-caption) {
		color: var(--muted);
		font-size: 12.5px;
	}

	:global(.a2ui-btn) {
		display: inline-flex;
		align-items: center;
		justify-content: center;
		gap: 6px;
		align-self: flex-start;
		border: 1px solid var(--line);
		background: var(--panel);
		color: var(--fg);
		border-radius: 6px;
		padding: 6px 12px;
		cursor: pointer;
		font: inherit;
		font-weight: 500;
	}

	:global(.a2ui-btn:hover:not(:disabled)) {
		border-color: var(--muted);
	}

	:global(.a2ui-btn.a2ui-primary) {
		background: var(--accent);
		border-color: var(--accent);
		color: #fff;
	}

	:global(.a2ui-btn.a2ui-borderless) {
		border-color: transparent;
		background: transparent;
		color: var(--accent);
		padding-inline: 4px;
	}

	:global(.a2ui-btn:disabled) {
		opacity: 0.5;
		cursor: not-allowed;
	}

	:global(.a2ui-btn .a2ui-text) {
		color: inherit;
	}

	:global(.a2ui-img) {
		display: block;
		max-width: 100%;
		border-radius: 6px;
	}

	:global(.a2ui-img[data-fit='cover']) {
		object-fit: cover;
	}
	:global(.a2ui-img[data-fit='contain']) {
		object-fit: contain;
	}
	:global(.a2ui-img[data-variant='avatar']) {
		width: 56px;
		height: 56px;
	}
	:global(.a2ui-img[data-variant='icon']) {
		width: 24px;
		height: 24px;
	}

	:global(.a2ui-icon) {
		display: inline-block;
		font-size: 12px;
		color: var(--muted);
		border: 1px solid var(--line);
		border-radius: 4px;
		padding: 1px 5px;
	}

	:global(.a2ui-divider) {
		border-top: 1px solid var(--line);
		width: 100%;
		margin: 2px 0;
	}

	:global(.a2ui-divider.a2ui-divider-v) {
		border-top: 0;
		border-left: 1px solid var(--line);
		width: 1px;
		align-self: stretch;
		min-height: 16px;
	}

	:global(.a2ui-field) {
		display: grid;
		gap: 4px;
		font-size: 13px;
	}

	:global(.a2ui-label) {
		font-size: 12px;
		font-weight: 500;
		color: var(--muted);
	}

	:global(.a2ui-input) {
		border: 1px solid var(--line);
		background: var(--bg);
		color: var(--fg);
		border-radius: 6px;
		padding: 6px 9px;
		width: 100%;
		min-width: 0;
		font: inherit;
	}

	:global(textarea.a2ui-input) {
		min-height: 64px;
		resize: vertical;
	}

	:global(.a2ui-check) {
		display: inline-flex;
		align-items: center;
		gap: 6px;
		font-size: 13px;
	}

	:global(.a2ui-choice) {
		display: grid;
		gap: 6px;
	}

	:global(.a2ui-slider) {
		width: 100%;
		accent-color: var(--accent);
	}

	:global(.a2ui-tabs) {
		display: grid;
		gap: 8px;
	}

	:global(.a2ui-tabbar) {
		display: flex;
		gap: 2px;
		border-bottom: 1px solid var(--line);
		flex-wrap: wrap;
	}

	:global(.a2ui-tab) {
		border: 0;
		background: none;
		color: var(--muted);
		padding: 6px 10px;
		cursor: pointer;
		border-bottom: 2px solid transparent;
		margin-bottom: -1px;
		font: inherit;
	}

	:global(.a2ui-tab[aria-selected='true']) {
		color: var(--fg);
		border-bottom-color: var(--accent);
	}

	:global(.a2ui-tabbody) {
		min-width: 0;
	}

	:global(.a2ui-modal) {
		display: grid;
		gap: 8px;
	}
</style>

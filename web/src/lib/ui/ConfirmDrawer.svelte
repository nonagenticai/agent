<script lang="ts">
	// A one-question confirmation drawer for an action that changes shared platform state (a pack pin, an industry,
	// a template tag). The caller owns the action; this only asks. Written after the live audit found four
	// destructive controls that fired on a single click: on a shared platform, "retire" is never one click.
	import Drawer from './Drawer.svelte';

	let {
		open = $bindable(false),
		title,
		body,
		confirmLabel = 'Confirm',
		busy = false,
		onconfirm,
	}: {
		open?: boolean;
		title: string;
		body?: string;
		confirmLabel?: string;
		busy?: boolean;
		onconfirm: () => void;
	} = $props();
</script>

<Drawer bind:open {title}>
	{#snippet sub()}
		{#if body}<span>{body}</span>{/if}
	{/snippet}
	<div class="row">
		<button class="btn" type="button" onclick={() => (open = false)}>Cancel</button>
		<button class="btn danger" type="button" disabled={busy} onclick={onconfirm}>{confirmLabel}</button>
	</div>
</Drawer>

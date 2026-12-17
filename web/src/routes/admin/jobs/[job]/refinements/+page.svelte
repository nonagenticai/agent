<script lang="ts">
	// J13 Base & refinements — the job's design workspace: base vs your refinements, draft changes, settings, languages,
	// instructions and context spaces. Rendered directly from RefinementsPanel.
	import PageHead from '$lib/ui/PageHead.svelte';
	import RefinementsPanel from './RefinementsPanel.svelte';
</script>

<PageHead
	id="J13"
	sub="This job's workspace. Your agent runs a read-only template base with your refinements on top. Whatever you change on any design page is saved to the draft here — tried in the test chat, and live only when you publish."
/>

<RefinementsPanel />

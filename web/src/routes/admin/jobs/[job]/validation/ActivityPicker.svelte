<script lang="ts">
	// The activity field of a validation question: the job journey's activities are offered as suggestions, while
	// any free-text key stays accepted (a question may name an activity the current journey does not list).
	import type { ActivityChoice } from './scenarios';

	let {
		id,
		value = $bindable(''),
		activities = [],
		label = 'Activity',
	}: {
		id: string;
		value?: string;
		activities?: ActivityChoice[];
		label?: string;
	} = $props();

	const listId = $derived(`${id}-activities`);
</script>

<div class="field">
	<label for={id}>{label}</label>
	<input {id} class="input mono" list={listId} placeholder="stage:activity" autocomplete="off" bind:value />
	<datalist id={listId}>
		{#each activities as a (a.key)}
			<option value={a.key}>{a.label}</option>
		{/each}
	</datalist>
	<span class="note">Pick an activity from the job’s journey, or type a key of your own.</span>
</div>

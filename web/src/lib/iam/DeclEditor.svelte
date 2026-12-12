<script lang="ts">
	// "Inputs & state" editor shared by a job's tool page (A2) and the steps of a tenant identity procedure (A3).
	// Each input comes from the conversation (the model) or from a state key, which is already there, is the output of
	// another tool, or is asked of the user. Each output may be written to a state key. All conversion lives in
	// `$lib/iam/policy`; this component only edits the rows.
	import type { DeclForm, InputMode, ToolChoice } from './policy';
	import Select from '$lib/ui/Select.svelte';

	let {
		form = $bindable(),
		tools,
		disabled = false,
		idPrefix = 'decl',
		identity = false,
	}: {
		form: DeclForm;
		tools: ToolChoice[];
		disabled?: boolean;
		idPrefix?: string;
		/** A tenant identity procedure: an output may also write the person's identity. A job's tool policy may not. */
		identity?: boolean;
	} = $props();

	const MODES: [InputMode, string][] = [
		['model', 'From the conversation (model)'],
		['state', 'From state: already there'],
		['tool', 'From state: output of another tool'],
		['ask', 'From state: ask the user'],
	];
	const outputsOf = (op: string) => tools.find((t) => t.key === op)?.output_fields ?? [];
	const MODE_KEYS = MODES.map(([v]) => v);
	const modeLabel = (m: InputMode) => MODES.find(([v]) => v === m)?.[1] ?? m;
	const OUTPUT_KINDS: ('value' | 'secret')[] = ['value', 'secret'];
	const OUTPUT_KIND_LABEL: Record<'value' | 'secret', string> = {
		value: 'Value',
		secret: 'Secret (sealed, never shown to the model)',
	};
</script>

<div class="stack decl" data-testid="{idPrefix}-editor">
	<section>
		<h4>Inputs</h4>
		{#if form.inputs.length === 0}<p class="muted small">This tool has no inputs.</p>{/if}
		{#each form.inputs as r, i (r.field)}
			<div class="decl-row" data-testid="{idPrefix}-input-{r.field}">
				<span class="mono decl-field">{r.field}</span>
				<Select
					class="input"
					ariaLabel="Where {r.field} comes from"
					options={MODE_KEYS}
					labelOf={modeLabel}
					bind:value={form.inputs[i]!.mode}
					{disabled}
				/>
				{#if r.mode !== 'model'}
					<label class="field inline">
						<span class="label small">State key</span>
						<input
							class="input mono"
							aria-label="State key for {r.field}"
							placeholder="customer_id"
							{disabled}
							bind:value={form.inputs[i]!.key}
						/>
					</label>
				{/if}
				{#if r.mode === 'tool'}
					<label class="field inline">
						<span class="label small">Tool</span>
						<!-- the empty value shows nothing; it used to read “Choose a tool…” -->
						<Select
							class="input"
							ariaLabel="Tool that provides {r.field}"
							options={tools.map((t) => t.key)}
							{disabled}
							bind:value={form.inputs[i]!.tool}
							onchange={() => (form.inputs[i]!.output = '')}
						/>
					</label>
					<label class="field inline">
						<span class="label small">Output field</span>
						<!-- the empty value shows nothing; it used to read “Choose a field…” -->
						<Select
							class="input"
							ariaLabel="Output field that provides {r.field}"
							options={outputsOf(r.tool)}
							{disabled}
							bind:value={form.inputs[i]!.output}
						/>
					</label>
				{:else if r.mode === 'ask'}
					<label class="field inline wide">
						<span class="label small">What the agent says</span>
						<input
							class="input"
							aria-label="Prompt for {r.field}"
							placeholder="Please enter the code we just sent you"
							{disabled}
							bind:value={form.inputs[i]!.prompt}
						/>
					</label>
					<label class="opt inline">
						<input type="checkbox" {disabled} bind:checked={form.inputs[i]!.secret} /> Secret (hidden from the transcript)
					</label>
					<label class="field inline">
						<span class="label small">Retries</span>
						<input
							class="input narrow"
							type="number"
							min="0"
							max="9"
							aria-label="Retries for {r.field}"
							{disabled}
							bind:value={form.inputs[i]!.retries}
						/>
					</label>
				{/if}
			</div>
		{/each}
	</section>

	<section>
		<h4>Outputs → state</h4>
		{#if identity}
			<p class="muted small" data-testid="{idPrefix}-identity-hint">
				The person’s identity: write <span class="mono">subject</span> (their id) — and optionally
				<span class="mono">email</span> and <span class="mono">name</span> — to make the conversation known. One
				step of the procedure writes the subject.
			</p>
		{/if}
		{#if form.outputs.length === 0}<p class="muted small">This tool returns no fields.</p>{/if}
		{#each form.outputs as r, i (r.field)}
			<div class="decl-row" data-testid="{idPrefix}-output-{r.field}">
				<label class="opt inline">
					<input type="checkbox" {disabled} bind:checked={form.outputs[i]!.write} />
					Write <span class="mono">{r.field}</span> to state
				</label>
				{#if r.write}
					<label class="field inline">
						<span class="label small">State key</span>
						<input
							class="input mono"
							aria-label="State key written from {r.field}"
							placeholder="auth_token"
							{disabled}
							bind:value={form.outputs[i]!.key}
						/>
					</label>
					<Select
						class="input"
						ariaLabel="Kind of {r.field}"
						options={OUTPUT_KINDS}
						labelOf={(k) => OUTPUT_KIND_LABEL[k]}
						{disabled}
						bind:value={form.outputs[i]!.kind}
					/>
					<label class="field inline">
						<span class="label small">Expires after (seconds)</span>
						<input
							class="input narrow"
							inputmode="numeric"
							aria-label="Expiry in seconds of {r.field}"
							placeholder="never"
							{disabled}
							bind:value={form.outputs[i]!.ttl}
						/>
					</label>
					<label class="opt inline">
						<input type="checkbox" {disabled} bind:checked={form.outputs[i]!.persist} /> Keep for this customer's
						next conversations
					</label>
				{/if}
			</div>
		{/each}
	</section>
</div>

<style>
	.decl-row {
		display: flex;
		flex-wrap: wrap;
		gap: 0.5rem 0.75rem;
		align-items: end;
		padding: 0.5rem 0;
		border-bottom: 1px solid var(--line, #e5e5e5);
	}
	.decl-field {
		min-width: 8rem;
		align-self: center;
	}
	.field.inline {
		display: flex;
		flex-direction: column;
		gap: 0.15rem;
	}
	.field.wide {
		flex: 1 1 16rem;
	}
	.narrow {
		width: 6rem;
	}
</style>

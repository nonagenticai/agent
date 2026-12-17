<script lang="ts">
	// Slot rows of the surface-template editor: each row declares a typed slot (the schema `surface.show` validates
	// the model's values against and components bind with `{"@path": "/<slot>"}`). Only the controls relevant to the
	// chosen type are shown; `buildSlots` in $lib/surfaces/template turns the rows into the template's `slots`.
	import type { SurfaceSlotType } from '$lib/api/types/interaction';
	import { MAX_SLOTS, SLOT_TYPES, emptySlotDraft, type SlotDraft } from '$lib/surfaces/template';

	let { drafts = $bindable() }: { drafts: SlotDraft[] } = $props();

	function addSlot() {
		if (drafts.length >= MAX_SLOTS) return;
		drafts = [...drafts, emptySlotDraft()];
	}
	function removeSlot(index: number) {
		drafts = drafts.filter((_, i) => i !== index);
	}
</script>

<div class="slot-editor">
	<div class="split">
		<div>
			<span class="label">Slots</span>
			<p class="muted slot-hint">
				Typed values the model supplies to this template. Bind one inside a component with
				<code>{'{"@path": "/<slot>"}'}</code>.
			</p>
		</div>
		<div class="row">
			<span class="muted">{drafts.length}/{MAX_SLOTS}</span>
			<button
				class="btn sm"
				type="button"
				disabled={drafts.length >= MAX_SLOTS}
				onclick={addSlot}
				data-testid="surface-slot-add"
			>
				Add slot
			</button>
		</div>
	</div>

	{#if drafts.length === 0}
		<p class="empty">
			No slots declared. The template's components cannot use <code>@path</code> bindings yet.
		</p>
	{:else}
		<div class="slot-rows">
			{#each drafts as draft, i (i)}
				<div class="slot-row" data-testid="surface-slot-row">
					<div class="field">
						<label for="slot-name-{i}">Name</label>
						<input
							id="slot-name-{i}"
							class="input mono"
							type="text"
							placeholder="email"
							value={draft.name}
							oninput={(e) => (draft.name = e.currentTarget.value)}
						/>
					</div>
					<div class="field">
						<label for="slot-type-{i}">Type</label>
						<select
							id="slot-type-{i}"
							class="input"
							value={draft.type}
							onchange={(e) => (draft.type = e.currentTarget.value as SurfaceSlotType)}
						>
							{#each SLOT_TYPES as type (type)}
								<option value={type}>{type}</option>
							{/each}
						</select>
					</div>
					<div class="field slot-required">
						<label for="slot-required-{i}">Required</label>
						<input
							id="slot-required-{i}"
							type="checkbox"
							checked={draft.required}
							onchange={(e) => (draft.required = e.currentTarget.checked)}
						/>
					</div>
					{#if draft.type === 'integer' || draft.type === 'number'}
						<div class="field">
							<label for="slot-min-{i}">Min</label>
							<input
								id="slot-min-{i}"
								class="input"
								type="number"
								step={draft.type === 'integer' ? 1 : 'any'}
								placeholder="—"
								value={draft.min}
								oninput={(e) => (draft.min = e.currentTarget.value)}
							/>
						</div>
						<div class="field">
							<label for="slot-max-{i}">Max</label>
							<input
								id="slot-max-{i}"
								class="input"
								type="number"
								step={draft.type === 'integer' ? 1 : 'any'}
								placeholder="—"
								value={draft.max}
								oninput={(e) => (draft.max = e.currentTarget.value)}
							/>
						</div>
					{:else if draft.type === 'string'}
						<div class="field">
							<label for="slot-maxlen-{i}">Max length</label>
							<input
								id="slot-maxlen-{i}"
								class="input"
								type="number"
								min="1"
								max="200"
								step="1"
								placeholder="200"
								value={draft.max_length}
								oninput={(e) => (draft.max_length = e.currentTarget.value)}
							/>
						</div>
					{:else if draft.type === 'enum'}
						<div class="field slot-values">
							<label for="slot-values-{i}">Values (comma-separated)</label>
							<input
								id="slot-values-{i}"
								class="input"
								type="text"
								placeholder="basic, pro"
								value={draft.values}
								oninput={(e) => (draft.values = e.currentTarget.value)}
							/>
						</div>
					{/if}
					<div class="slot-actions">
						<button
							class="btn sm danger"
							type="button"
							onclick={() => removeSlot(i)}
							aria-label={`Remove slot ${draft.name || i + 1}`}
						>
							Remove
						</button>
					</div>
				</div>
			{/each}
		</div>
	{/if}
</div>

<style>
	.slot-editor {
		display: grid;
		gap: 8px;
	}
	.slot-hint {
		margin: 2px 0 0;
	}
	.slot-rows {
		display: grid;
		gap: 8px;
	}
	.slot-row {
		display: grid;
		grid-template-columns: minmax(120px, 1.2fr) minmax(96px, 0.8fr) 76px repeat(2, minmax(72px, 0.6fr)) auto;
		gap: 8px;
		align-items: end;
		padding: 8px 10px;
		border: 1px solid var(--line-2);
		border-radius: 6px;
		background: var(--sunk);
	}
	.slot-required input {
		width: auto;
		margin-bottom: 7px;
	}
	.slot-values {
		grid-column: span 2;
	}
	.slot-actions {
		align-self: end;
	}
	@media (max-width: 760px) {
		.slot-row {
			grid-template-columns: repeat(2, minmax(0, 1fr));
		}
		.slot-values {
			grid-column: span 2;
		}
	}
</style>

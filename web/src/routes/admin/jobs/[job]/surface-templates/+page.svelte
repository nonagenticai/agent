<script lang="ts">
	// J27 Surface templates: the job's A2UI surface templates (the `surface.show` registry in the web-presence
	// stack). A template declares typed slots and Basic Catalog components whose dynamic properties bind
	// `{"@path": "/<slot>"}`; the assistant calls `surface.show {template, params}`, the server validates the values
	// against the slot schema and streams a `kind:"surface"` frame the public widget renders.
	//
	// Authoring here is draft-only (D54): every save is an overlay row in the job's draft, tried in the test chat
	// and carried to customers by the next release. The editor validates locally against the same rules the server
	// enforces (`interaction/surface_template.rs`) and still shows the server's 422 message verbatim. The live
	// preview renders the Basic Catalog subset the public widget draws, DOM-safe and with `@path` bindings resolved
	// against editable sample slot values.
	import { onMount } from 'svelte';
	import { api, app } from '$lib/app.svelte';
	import { ApiError } from '$lib/api/errors';
	import { session } from '$lib/auth/session.svelte';
	import { canWrite as canWriteFn, writeHint } from '$lib/auth/roles';
	import { Resource } from '$lib/load.svelte';
	import PageHead from '$lib/ui/PageHead.svelte';
	import Freshness from '$lib/ui/Freshness.svelte';
	import Card from '$lib/ui/Card.svelte';
	import Callout from '$lib/ui/Callout.svelte';
	import Chip from '$lib/ui/Chip.svelte';
	import ConfirmDrawer from '$lib/ui/ConfirmDrawer.svelte';
	import Unavailable from '$lib/ui/Unavailable.svelte';
	import DraftBar from '$lib/release/DraftBar.svelte';
	import { toast } from '$lib/ui/toaster.svelte';
	import SurfacePreview from '$lib/surfaces/SurfacePreview.svelte';
	import SlotEditor from './SlotEditor.svelte';
	import type { SurfaceAction } from '$lib/surfaces/render';
	import type { SurfaceSlot, SurfaceTemplate } from '$lib/api/types/interaction';
	import {
		EXAMPLE_TEMPLATES,
		MAX_DESCRIPTION_CHARS,
		PREVIEW_COMPONENTS,
		blankTemplate,
		buildTemplate,
		cloneTemplate,
		parseComponentsJson,
		sampleData,
		slotsToDrafts,
		type SlotDraft,
	} from '$lib/surfaces/template';

	const res = new Resource<SurfaceTemplate[]>(
		() => api().surfaceTemplates(app.job),
		(d) => d.length === 0,
	);
	onMount(() => void res.refresh());

	const canWrite = $derived(canWriteFn(session, 'job_designer'));
	const templates = $derived(res.value.state === 'ok' || res.value.state === 'empty' ? res.value.data : []);

	let mode = $state<'none' | 'new' | 'edit'>('none');
	/** The key as stored (the PUT path) while editing an existing template. */
	let editingKey = $state('');
	let keyInput = $state('');
	let description = $state('');
	let slotDrafts = $state<SlotDraft[]>([]);
	let componentsText = $state('');
	let serverError = $state('');
	let saving = $state(false);
	let deleting = $state(false);
	let confirmOpen = $state(false);
	let sampleOverrides = $state<Record<string, unknown>>({});
	let lastAction = $state<SurfaceAction | null>(null);

	const built = $derived(buildTemplate(keyInput, description, slotDrafts, componentsText));
	const defaultSamples = $derived(sampleData(built.slots));
	const keyExists = $derived(mode === 'new' && templates.some((t) => t.key === keyInput.trim()));
	const slotEntries = $derived(Object.entries(built.slots));

	function compatibleSample(slot: SurfaceSlot, value: unknown): boolean {
		switch (slot.type) {
			case 'boolean':
				return typeof value === 'boolean';
			case 'enum':
				return typeof value === 'string' && (slot.values ?? []).includes(value);
			case 'integer':
				return typeof value === 'number' && Number.isInteger(value);
			case 'number':
				return typeof value === 'number' && Number.isFinite(value);
			case 'string':
				return typeof value === 'string';
			default:
				return false;
		}
	}

	const previewData = $derived.by(() => {
		const out: Record<string, unknown> = {};
		for (const [name, slot] of slotEntries) {
			const has = Object.prototype.hasOwnProperty.call(sampleOverrides, name);
			const override = has ? sampleOverrides[name] : undefined;
			out[name] = has && compatibleSample(slot, override) ? override : defaultSamples[name];
		}
		return out;
	});

	function loadIntoEditor(template: SurfaceTemplate, editExisting: boolean) {
		const copy = cloneTemplate(template);
		mode = editExisting ? 'edit' : 'new';
		editingKey = editExisting ? copy.key : '';
		keyInput = copy.key;
		description = typeof copy.description === 'string' ? copy.description : '';
		slotDrafts = slotsToDrafts(copy.slots);
		componentsText = JSON.stringify(copy.components ?? [], null, 2);
		serverError = '';
		sampleOverrides = {};
		lastAction = null;
	}

	function startNew() {
		loadIntoEditor(blankTemplate(), false);
	}

	function editTemplate(template: SurfaceTemplate) {
		loadIntoEditor(template, true);
	}

	function loadExample(key: string) {
		const example = EXAMPLE_TEMPLATES.find((t: SurfaceTemplate) => t.key === key);
		if (example) loadIntoEditor(example, false);
	}

	function clearEditor() {
		mode = 'none';
		editingKey = '';
		keyInput = '';
		description = '';
		slotDrafts = [];
		componentsText = '';
		serverError = '';
		sampleOverrides = {};
		lastAction = null;
	}

	function formatComponents() {
		const parsed = parseComponentsJson(componentsText);
		if (parsed.error) {
			toast(parsed.error, 'err');
			return;
		}
		componentsText = JSON.stringify(parsed.components, null, 2);
	}

	function setSample(name: string, value: unknown) {
		sampleOverrides = { ...sampleOverrides, [name]: value };
	}

	function handlePreviewAction(action: SurfaceAction) {
		lastAction = action;
	}

	const errorText = (e: unknown) =>
		e instanceof ApiError
			? `${e.message}${e.code ? ` (${e.code})` : ''}`
			: e instanceof Error
				? e.message
				: String(e);

	async function save() {
		serverError = '';
		const result = built;
		if (result.errors.length || !result.template) return;
		saving = true;
		try {
			const saved = await api().saveSurfaceTemplate(app.job, result.template.key, result.template);
			toast(
				`Surface template ${saved.key} saved to draft — try it in the test chat; customers get it when you publish.`,
			);
			await res.refresh();
			loadIntoEditor(saved, true);
		} catch (e) {
			serverError = errorText(e);
		} finally {
			saving = false;
		}
	}

	async function remove() {
		if (!editingKey) return;
		const key = editingKey;
		deleting = true;
		serverError = '';
		try {
			await api().deleteSurfaceTemplate(app.job, key);
			toast(`Surface template ${key} deleted from the draft.`);
			confirmOpen = false;
			clearEditor();
			await res.refresh();
		} catch (e) {
			serverError = errorText(e);
			confirmOpen = false;
		} finally {
			deleting = false;
		}
	}
</script>

<PageHead
	id="J27"
	sub="A2UI surface templates this job can show in web chat. A template declares typed slots and Basic Catalog components bound to them; the assistant shows one with surface.show and the public widget renders it."
	help="Templates are design content: every save lands in this job's draft and reaches visitors when a release containing it is published. The server validates each template against the vendored Basic Catalog and the slot schema before storing it."
>
	{#snippet actions()}
		<Freshness resource={res} />
		<button class="btn primary" type="button" onclick={startNew} data-testid="surface-template-new">
			New template
		</button>
	{/snippet}
</PageHead>

<!-- surface_template::save records its draft change under page J5; keep the draft bar's "here" count accurate. -->
<DraftBar page="J5" tick={res.value} />

{#if !canWrite}
	<p class="note">{writeHint('job_designer')} to create, edit or delete surface templates.</p>
{/if}

{#if res.value.state === 'loading'}
	<p class="muted" role="status">Loading surface templates…</p>
{:else if res.value.state === 'unavailable'}
	<Unavailable reason={res.value.reason} retry={res.retry} />
{:else}
	<div class="grid g-main">
		<div class="stack">
			<Card title="Templates" sub={`${templates.length} of up to 32 authored in this job's draft`}>
				{#snippet actions()}
					<button
						class="btn sm"
						type="button"
						onclick={() => loadExample('contact_card')}
						data-testid="surface-template-load-example"
					>
						Load contact_card example
					</button>
				{/snippet}
				{#if templates.length === 0}
					<div class="empty" data-testid="surface-templates-empty">
						This job has no surface templates yet. Surface cards (a contact card, a booking form, a pricing
						plan) are invisible to visitors until a template is authored and the assistant calls
						<code>surface.show</code>.
						<div class="row empty-actions">
							<button
								class="btn sm primary"
								type="button"
								onclick={() => loadExample('contact_card')}
								data-testid="surface-template-empty-example"
							>
								Start from the contact_card example
							</button>
							<button class="btn sm" type="button" onclick={startNew}>Blank template</button>
						</div>
					</div>
				{:else}
					<ul class="list-plain" data-testid="surface-templates-list">
						{#each templates as template (template.key)}
							<li>
								<div class="template-meta">
									<div class="row">
										<span class="mono cell-title">{template.key}</span>
										{#if mode === 'edit' && editingKey === template.key}
											<Chip text="editing" variant="accent" />
										{/if}
									</div>
									<span class="cell-sub">{template.description || 'No description'}</span>
									<span class="muted">
										{Object.keys(template.slots ?? {}).length} slot{Object.keys(template.slots ?? {})
											.length === 1
											? ''
											: 's'} · {Array.isArray(template.components) ? template.components.length : 0} component{Array.isArray(
											template.components,
										) && template.components.length === 1
											? ''
											: 's'}
									</span>
								</div>
								<div class="row">
									<button
										class="btn sm"
										type="button"
										onclick={() => editTemplate(template)}
										data-testid={`surface-template-edit-${template.key}`}
									>
										Edit
									</button>
								</div>
							</li>
						{/each}
					</ul>
				{/if}
			</Card>

			{#if mode !== 'none'}
				<Card
					title={mode === 'edit' ? `Edit ${editingKey}` : 'New template'}
					sub="Saved to the job's draft; validated by the server against the Basic Catalog before storing."
				>
					<form
						class="stack"
						onsubmit={(e) => {
							e.preventDefault();
							void save();
						}}
						data-testid="surface-template-editor"
					>
						<div class="form-grid">
							<div class="field">
								<label for="st-key">Key</label>
								<input
									id="st-key"
									class="input mono"
									type="text"
									placeholder="contact_card"
									autocomplete="off"
									bind:value={keyInput}
									disabled={mode === 'edit'}
								/>
								<span class="hint">
									Lower-case letters, digits and underscores, starting with a letter (up to 64). Also the A2UI
									surface id.
								</span>
							</div>
							<div class="field">
								<label for="st-desc">Description</label>
								<input
									id="st-desc"
									class="input"
									type="text"
									maxlength={MAX_DESCRIPTION_CHARS}
									placeholder="What the model reads when choosing this template"
									bind:value={description}
								/>
								<span class="hint">
									{Array.from(description).length}/{MAX_DESCRIPTION_CHARS} characters — one line the model reads.
								</span>
							</div>
						</div>
						{#if keyExists}
							<p class="note">
								A template with key <span class="mono">{keyInput.trim()}</span> already exists; saving replaces
								it.
							</p>
						{/if}

						<SlotEditor bind:drafts={slotDrafts} />

						<div class="field">
							<label for="st-components">Components JSON</label>
							<div class="row">
								<button class="btn sm" type="button" onclick={formatComponents}>Format JSON</button>
								<span class="muted">
									Basic Catalog components as a JSON array, <span class="mono">root</span> included. Props
									bind slots with <span class="mono">{'{"@path": "/<slot>"}'}</span>.
								</span>
							</div>
							<textarea
								id="st-components"
								class="input code-input"
								rows="16"
								spellcheck="false"
								placeholder="[ … ]"
								bind:value={componentsText}
								data-testid="surface-template-components"></textarea>
						</div>

						{#if built.errors.length}
							<Callout
								kind="err"
								title={`${built.errors.length} validation problem${built.errors.length === 1 ? '' : 's'}`}
							>
								<ul class="error-list" data-testid="surface-template-errors">
									{#each built.errors as error (error)}
										<li>{error}</li>
									{/each}
								</ul>
							</Callout>
						{/if}
						{#if serverError}
							<Callout kind="err" title="The server refused this template">
								<span data-testid="surface-template-server-error">{serverError}</span>
							</Callout>
						{/if}

						<div class="row">
							<button
								class="btn primary"
								type="submit"
								disabled={!canWrite || saving || built.errors.length > 0}
								title={!canWrite ? writeHint('job_designer') : undefined}
								data-testid="surface-template-save"
							>
								{saving ? 'Saving…' : 'Save to draft'}
							</button>
							<button class="btn" type="button" onclick={clearEditor} disabled={saving}>Cancel</button>
							{#if mode === 'edit'}
								<button
									class="btn danger"
									type="button"
									onclick={() => (confirmOpen = true)}
									disabled={!canWrite || saving || deleting}
									title={!canWrite ? writeHint('job_designer') : undefined}
									data-testid="surface-template-delete"
								>
									Delete
								</button>
							{/if}
							{#if !canWrite}
								<span class="muted">{writeHint('job_designer')} to save or delete.</span>
							{:else if built.errors.length}
								<span class="muted">Fix the validation problems to enable saving.</span>
							{:else}
								<span class="muted">
									Saves to this job's draft — try it in the test chat before publishing.
								</span>
							{/if}
						</div>
					</form>
				</Card>
			{/if}
		</div>

		<div class="stack">
			<Card
				title="Live preview"
				sub="Rendered with sample slot values — the same Basic Catalog subset the public widget draws."
			>
				{#if mode === 'none'}
					<p class="muted">Select a template to edit, or start a new one, to see its live preview.</p>
				{:else}
					{#if slotEntries.length > 0}
						<div class="stack samples">
							<span class="label">Sample slot values</span>
							<div class="sample-grid">
								{#each slotEntries as [name, slot] (name)}
									<div class="field">
										<label for="sample-{name}">
											{name} <span class="muted">· {slot.type}{slot.required ? ' · required' : ''}</span>
										</label>
										{#if slot.type === 'boolean'}
											<input
												id="sample-{name}"
												type="checkbox"
												checked={previewData[name] === true}
												onchange={(e) => setSample(name, e.currentTarget.checked)}
											/>
										{:else if slot.type === 'enum'}
											<select
												id="sample-{name}"
												class="input"
												value={String(previewData[name] ?? '')}
												onchange={(e) => setSample(name, e.currentTarget.value)}
											>
												{#each slot.values ?? [] as option (option)}
													<option value={option}>{option}</option>
												{/each}
											</select>
										{:else if slot.type === 'integer' || slot.type === 'number'}
											<input
												id="sample-{name}"
												class="input"
												type="number"
												step={slot.type === 'integer' ? 1 : 'any'}
												min={slot.min}
												max={slot.max}
												value={String(previewData[name] ?? '')}
												oninput={(e) =>
													setSample(name, e.currentTarget.value === '' ? '' : Number(e.currentTarget.value))}
											/>
										{:else}
											<input
												id="sample-{name}"
												class="input"
												type="text"
												value={String(previewData[name] ?? '')}
												oninput={(e) => setSample(name, e.currentTarget.value)}
											/>
										{/if}
									</div>
								{/each}
							</div>
						</div>
					{:else}
						<p class="muted">This template declares no slots; bindings have nothing to resolve against.</p>
					{/if}

					{#if built.components === null}
						<Callout kind="gap" title="Preview needs valid components JSON">
							<span>Fix the components JSON above to see the template rendered.</span>
						</Callout>
					{:else if built.components.length === 0}
						<div class="empty">Add at least one component to see the preview.</div>
					{:else}
						<SurfacePreview
							components={built.components}
							data={previewData}
							surfaceId={keyInput.trim() || 'preview'}
							onAction={handlePreviewAction}
						/>
					{/if}

					{#if lastAction}
						<div class="preview-action" data-testid="surface-preview-action">
							<span class="label">Last preview action</span>
							<span class="mono">{lastAction.name} · {lastAction.sourceComponentId}</span>
							<pre class="code">{JSON.stringify(lastAction, null, 2)}</pre>
						</div>
					{/if}
				{/if}
			</Card>

			<Card title="Examples & hints">
				<div class="stack">
					<p class="muted">Start from a ready example, then change the key and components to fit the job.</p>
					<div class="row">
						<button
							class="btn sm"
							type="button"
							onclick={() => loadExample('contact_card')}
							data-testid="surface-example-contact-card"
						>
							contact_card
						</button>
						<button
							class="btn sm"
							type="button"
							onclick={() => loadExample('booking_form')}
							data-testid="surface-example-booking-form"
						>
							booking_form
						</button>
					</div>
					<ul class="hints">
						<li>
							Slot types: <span class="mono">integer, number, boolean, string, enum</span>. An enum declares
							comma-separated values; a string may cap <span class="mono">max_length</span> (1–200).
						</li>
						<li>
							Bindings are <span class="mono">{'{"@path": "/<slot>"}'}</span> against a declared slot. URLs (<span
								class="mono"
							>
								url
							</span>, <span class="mono">src</span>, …) must be literal; a slot cannot supply a URL.
						</li>
						<li>
							Buttons dispatch an agent event:
							<span class="mono">
								{'{"action": {"event": {"name": "contact_request", "context": {"email": {"@path": "/email"}}}}}'}
							</span>. Function actions are refused in v1.
						</li>
						<li>
							One component has id <span class="mono">root</span>; every other component must be reachable
							from it, with no cycles.
						</li>
						<li>Preview renders: {PREVIEW_COMPONENTS.join(', ')}.</li>
						<li>
							The backend validates every save against the vendored Basic Catalog and refuses unknown
							properties; its message is shown above the save button.
						</li>
					</ul>
				</div>
			</Card>
		</div>
	</div>

	<ConfirmDrawer
		bind:open={confirmOpen}
		title="Delete surface template?"
		body={`${editingKey} will be removed from this job's draft. Published releases keep their copy until a release without it is published.`}
		confirmLabel="Delete template"
		busy={deleting}
		onconfirm={remove}
	/>
{/if}

<style>
	.hint {
		font-size: 11.5px;
		color: var(--faint);
	}
	.code-input {
		font-family: var(--mono);
		font-size: 12.5px;
		line-height: 1.5;
		min-height: 240px;
	}
	.template-meta {
		display: grid;
		gap: 2px;
		min-width: 0;
	}
	.error-list {
		margin: 0;
		padding-left: 18px;
		display: grid;
		gap: 2px;
	}
	.samples {
		gap: 6px;
	}
	.sample-grid {
		display: grid;
		grid-template-columns: repeat(auto-fit, minmax(160px, 1fr));
		gap: 8px;
	}
	.preview-action {
		display: grid;
		gap: 4px;
		padding: 8px 10px;
		border: 1px solid var(--line-2);
		border-radius: 6px;
		background: var(--sunk);
	}
	.preview-action pre {
		max-height: 200px;
	}
	.hints {
		margin: 0;
		padding-left: 18px;
		display: grid;
		gap: 6px;
		font-size: 13px;
		color: var(--muted);
	}
	.empty-actions {
		margin-top: 8px;
	}
	.hints .mono {
		color: var(--fg);
	}
</style>

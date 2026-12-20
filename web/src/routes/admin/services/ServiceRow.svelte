<script lang="ts">
	// One canonical tenant service row: source (tenant / standard_dependency / unconfigured), provider + format selects,
	// destination URL, model, closed settings, write-only token (token_present only, never the token), Test, Save, Clear.
	import { api } from '$lib/app.svelte';
	import { writeHint } from '$lib/auth/roles';
	import type { ServiceProbeOut, ServiceView } from '$lib/api/types/services';
	import {
		PROBE_STATE_INFO,
		SOURCE_VARIANT,
		supportsModel,
		supportsProvider,
		type ServiceSpec,
	} from '$lib/services/catalogue';
	import { toast } from '$lib/ui/toaster.svelte';
	import Chip from '$lib/ui/Chip.svelte';
	import Select from '$lib/ui/Select.svelte';
	import {
		buildProbeBody,
		buildWriteBody,
		draftFromView,
		errorText,
		providerOptions,
		strataNote,
		type ServiceDraft,
	} from './logic';

	let {
		spec,
		view,
		canWrite,
		onchange = () => {},
	}: {
		spec: ServiceSpec;
		view: ServiceView;
		canWrite: boolean;
		onchange?: () => void;
	} = $props();

	// svelte-ignore state_referenced_locally
	let localView = $state<ServiceView>(view);
	// svelte-ignore state_referenced_locally
	let draft = $state<ServiceDraft>(draftFromView(view, spec));
	// svelte-ignore state_referenced_locally
	let lastView = JSON.stringify(view);
	let busy = $state<'test' | 'save' | 'clear' | null>(null);
	let error = $state('');
	let probe = $state<ServiceProbeOut | null>(null);

	$effect(() => {
		const sig = JSON.stringify(view);
		if (sig !== lastView) {
			lastView = sig;
			localView = view;
			draft = draftFromView(view, spec);
			probe = null;
			error = '';
		}
	});

	const settingsProps = $derived(Object.entries(spec.settings_schema));
	const provider = $derived(providerOptions(spec));
	const readOnlyTitle = $derived(canWrite ? undefined : writeHint('tenant_admin'));

	async function runTest() {
		busy = 'test';
		error = '';
		try {
			const body = buildProbeBody(spec, draft);
			probe = await api().serviceTest(spec.key, body);
		} catch (e) {
			probe = null;
			error = errorText(e);
		} finally {
			busy = null;
		}
	}

	async function save() {
		error = '';
		const built = buildWriteBody(spec, draft, { tokenPresent: localView.token_present });
		if (!built.body || built.error) {
			error = built.error ?? 'Nothing to save.';
			return;
		}
		busy = 'save';
		try {
			const saved = await api().serviceSave(spec.key, built.body);
			localView = saved;
			draft = draftFromView(saved, spec);
			probe = null;
			toast(`${spec.label} saved.`);
			onchange();
		} catch (e) {
			error = errorText(e);
		} finally {
			busy = null;
		}
	}

	async function clearService() {
		busy = 'clear';
		error = '';
		try {
			const cleared = await api().serviceDelete(spec.key);
			localView = cleared;
			draft = draftFromView(cleared, spec);
			probe = null;
			toast(`${spec.label} cleared.`);
			onchange();
		} catch (e) {
			error = errorText(e);
		} finally {
			busy = null;
		}
	}
</script>

<section class="svc-row" id={spec.key} data-service={spec.key} data-testid={`service-row-${spec.key}`}>
	<header class="svc-head">
		<div class="svc-title">
			<h3>{spec.label}</h3>
			<span class="mono cell-sub">{spec.key}</span>
		</div>
		<div class="chips">
			<Chip text={localView.source} variant={SOURCE_VARIANT[localView.source]} />
			<Chip
				text={localView.token_present ? 'token present' : 'no token'}
				variant={localView.token_present ? 'ok' : 'muted'}
			/>
			{#if spec.slot_sync}
				<Chip
					text={`slot ${spec.slot_sync.owner}.${spec.slot_sync.slot}`}
					variant="muted"
					title={`Also synced into ${spec.slot_sync.owner} ${spec.slot_sync.slot}`}
				/>
			{/if}
		</div>
	</header>

	{#if spec.strata_standard_dependency}
		<p class="cell-sub svc-note" data-testid={`service-override-note-${spec.key}`}>
			{strataNote(localView.source)}
		</p>
	{/if}

	<fieldset class="fs" disabled={!canWrite || busy !== null}>
		<div class="form-grid">
			{#if supportsProvider(spec)}
				<label class="field">
					<span class="label">{spec.provider_label ?? 'Provider'}</span>
					<Select
						class="input"
						ariaLabel={spec.provider_label ?? 'Provider'}
						value={draft.provider}
						onchange={(v) => (draft.provider = v)}
						options={[...provider.options]}
						allowCustom={provider.allowCustom}
						placeholder={provider.allowCustom ? 'Provider name' : 'Choose a provider'}
					/>
				</label>
			{/if}

			{#if spec.formats.length > 0}
				<label class="field">
					<span class="label">Format</span>
					<Select
						class="input mono"
						ariaLabel="Format"
						value={draft.api_format}
						onchange={(v) => (draft.api_format = v)}
						options={[...spec.formats]}
						disabled={spec.formats.length === 1}
					/>
				</label>
			{/if}

			<label class="field">
				<span class="label">
					Destination URL{#if spec.strata_standard_dependency}
						(optional override){/if}
				</span>
				<input
					class="input mono"
					aria-label="Destination URL"
					bind:value={draft.destination_url}
					placeholder="https://provider.example/v1"
					autocomplete="off"
					spellcheck="false"
				/>
			</label>

			{#if supportsModel(spec)}
				<label class="field">
					<span class="label">Model</span>
					<input
						class="input mono"
						aria-label="Model"
						bind:value={draft.model}
						placeholder={spec.default_model ?? 'model-name'}
						autocomplete="off"
						spellcheck="false"
					/>
				</label>
			{/if}

			{#each settingsProps as [name, prop] (name)}
				<label class="field">
					<span class="label">{name}</span>
					<input
						class="input mono"
						aria-label={name}
						type={prop.type === 'integer' ? 'number' : 'text'}
						min={prop.type === 'integer' && prop.minimum !== undefined ? prop.minimum : undefined}
						maxlength={prop.type === 'string' && prop.maxLength !== undefined ? prop.maxLength : undefined}
						value={draft.settings[name] ?? ''}
						oninput={(e) => (draft.settings[name] = e.currentTarget.value)}
						autocomplete="off"
						spellcheck="false"
					/>
				</label>
			{/each}

			<label class="field">
				<span class="label">
					Token{#if spec.strata_standard_dependency}
						(optional override){/if}
				</span>
				<input
					class="input mono"
					type="password"
					aria-label="Token"
					autocomplete="new-password"
					bind:value={draft.token}
					placeholder={localView.token_present ? 'Leave blank to keep the stored token' : 'Paste the token'}
				/>
				<span class="cell-sub">
					Write-only: {localView.token_present
						? 'a token is stored; leave blank to keep it.'
						: 'no token is stored.'}
				</span>
			</label>
		</div>
	</fieldset>

	{#if error}
		<p class="cell-sub err-text" role="alert" data-testid={`service-error-${spec.key}`}>{error}</p>
	{/if}

	{#if probe}
		<div class="svc-probe" role="status" data-testid={`service-probe-${spec.key}`}>
			<Chip
				text={probe.state}
				variant={PROBE_STATE_INFO[probe.state]?.variant ?? 'muted'}
				title={PROBE_STATE_INFO[probe.state]?.description}
			/>
			<span class="cell-sub">source: {probe.source}</span>
			{#if probe.http_status != null}
				<span class="cell-sub">
					HTTP {probe.http_status}{probe.status_class ? ` (${probe.status_class})` : ''}
				</span>
			{/if}
			{#if probe.latency_ms != null}
				<span class="cell-sub">{probe.latency_ms} ms</span>
			{/if}
			{#if probe.destination_url}
				<span class="cell-sub mono">{probe.destination_url}</span>
			{/if}
			{#if probe.detail}
				<span class="cell-sub">{probe.detail}</span>
			{/if}
		</div>
	{/if}

	<div class="actions svc-actions">
		<button
			class="btn sm"
			type="button"
			title={readOnlyTitle}
			disabled={!canWrite || busy !== null}
			onclick={runTest}
		>
			{busy === 'test' ? 'Testing…' : 'Test'}
		</button>
		<button
			class="btn primary sm"
			type="button"
			title={readOnlyTitle}
			disabled={!canWrite || busy !== null}
			onclick={save}
		>
			{busy === 'save' ? 'Saving…' : 'Save'}
		</button>
		<button
			class="btn sm"
			type="button"
			title={readOnlyTitle}
			disabled={!canWrite || busy !== null}
			onclick={clearService}
		>
			{busy === 'clear' ? 'Clearing…' : 'Clear'}
		</button>
	</div>
</section>

<style>
	.svc-row {
		display: grid;
		gap: 10px;
		padding: 12px 14px;
		border: 1px solid var(--line);
		border-radius: var(--r);
		background: var(--panel);
		scroll-margin-top: 72px;
	}
	.svc-head {
		display: flex;
		flex-wrap: wrap;
		justify-content: space-between;
		align-items: flex-start;
		gap: 8px;
	}
	.svc-title {
		display: grid;
		gap: 2px;
	}
	.svc-title h3 {
		margin: 0;
		font-size: 14px;
	}
	.svc-note {
		margin: 0;
	}
	.fs {
		border: 0;
		padding: 0;
		margin: 0;
		min-width: 0;
	}
	.svc-probe {
		display: flex;
		flex-wrap: wrap;
		gap: 6px 10px;
		align-items: center;
		padding: 8px 10px;
		border: 1px solid var(--line);
		border-radius: var(--r);
		background: var(--sunk);
	}
	.svc-actions {
		margin-top: 2px;
	}
	.err-text {
		color: var(--err);
		margin: 0;
	}
</style>

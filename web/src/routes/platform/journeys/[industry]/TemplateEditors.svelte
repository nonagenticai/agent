<script lang="ts">
	// P8 template editing (B8 T4a, F-45–F-49): stage order and new stages, themes with their escalation weight,
	// per-industry channel status, example messages per stage × channel and stage knowledge kinds. Every control is
	// one API method of the designer; the grid it answers replaces the page's (`onChanged` refreshes it).
	//
	// Register A3-2: the theme escalation weight and the channel status are STAGED — changing one sends nothing;
	// Save applies them together, Undo discards them. Every other control writes on its own (rename, order, add).
	import { api, guard } from '$lib/app.svelte';
	import { pendingEditCount, stagedChannel, stagedWeight } from '$lib/journey/P8JourneyDesigner';
	import type { ChannelKey, ChannelStatus, IndustryJourney, StageKey } from '$lib/api/types/journey';
	import Card from '$lib/ui/Card.svelte';
	import Select from '$lib/ui/Select.svelte';

	let {
		j,
		industry,
		department,
		onChanged,
	}: {
		j: IndustryJourney;
		industry: string;
		department: string | undefined;
		onChanged: () => Promise<void> | void;
	} = $props();

	/** Run one write, then refresh the page's grid when it worked. */
	async function write(action: () => Promise<unknown>, ok: string): Promise<boolean> {
		const done = await guard(action, ok);
		if (done) await onChanged();
		return done;
	}

	const stages = $derived([...j.stages].sort((a, b) => a.order - b.order));
	const STATUSES: ChannelStatus[] = ['v1', 'later', 'out_of_scope'];

	// ---- stages: order + add (F-45) ----
	async function moveStage(i: number, by: -1 | 1) {
		const keys = stages.map((s) => s.key);
		const k = i + by;
		if (k < 0 || k >= keys.length) return;
		[keys[i], keys[k]] = [keys[k]!, keys[i]!];
		await write(() => api().reorderJourneyStages(industry, keys, department), 'Stage order saved.');
	}
	let sKey = $state('');
	let sLabel = $state('');
	let sDesc = $state('');
	let sAfter = $state('');
	async function addStage() {
		const input = {
			key: sKey.trim(),
			label: sLabel,
			description: sDesc,
			...(sAfter ? { after: sAfter as StageKey } : {}),
		};
		if (
			await write(() => api().addJourneyStage(industry, input, department), `Stage ${sKey.trim()} added.`)
		) {
			sKey = sLabel = sDesc = sAfter = '';
		}
	}

	// ---- themes (F-46) ----
	async function renameTheme(key: string, e: Event) {
		const el = e.currentTarget as HTMLInputElement;
		const ok = await write(
			() => api().updateJourneyTheme(industry, key as never, { label: el.value }, department),
			`Theme ${key} renamed.`,
		);
		if (!ok) el.focus();
	}
	/** Staged theme weights (key → 0–100) and channel statuses: nothing is sent until Save. */
	let pendingWeights = $state<Record<string, number>>({});
	let pendingChannels = $state<Record<string, ChannelStatus>>({});
	const pendingCount = $derived(pendingEditCount(pendingWeights, pendingChannels));

	function stageWeight(key: string, e: Event) {
		const el = e.currentTarget as HTMLInputElement;
		const value = Number(el.value);
		if (!Number.isFinite(value)) return;
		pendingWeights = { ...pendingWeights, [key]: Math.min(100, Math.max(0, Math.round(value))) };
	}

	/** Save the staged weights and statuses, in order; a failed write keeps the rest staged. */
	async function saveEdits() {
		for (const [key, value] of Object.entries(pendingWeights)) {
			const ok = await write(
				() => api().updateJourneyTheme(industry, key as never, { escalation_weight: value }, department),
				`Escalation weight of ${key} saved.`,
			);
			if (!ok) return;
			const rest = { ...pendingWeights };
			delete rest[key];
			pendingWeights = rest;
		}
		for (const [key, status] of Object.entries(pendingChannels)) {
			const ok = await write(
				() => api().setJourneyChannelStatus(industry, key as ChannelKey, status, department),
				`${key} is ${status.replace('_', ' ')} for ${j.label}.`,
			);
			if (!ok) return;
			const rest = { ...pendingChannels };
			delete rest[key];
			pendingChannels = rest;
		}
	}

	function undoEdits() {
		pendingWeights = {};
		pendingChannels = {};
	}
	let tKey = $state('');
	let tLabel = $state('');
	let tWeight = $state(10);
	async function addTheme() {
		const input = { key: tKey.trim(), label: tLabel, escalation_weight: Number(tWeight) };
		if (
			await write(() => api().addJourneyTheme(industry, input, department), `Theme ${tKey.trim()} added.`)
		) {
			tKey = tLabel = '';
			tWeight = 10;
		}
	}

	// ---- channels (F-49) ----
	function stageChannel(key: ChannelKey, status: string) {
		pendingChannels = { ...pendingChannels, [key]: status as ChannelStatus };
	}

	// ---- messages (F-48) ----
	let mStage = $state('');
	let mChannel = $state('');
	const msgStage = $derived(mStage || stages[0]?.key || '');
	const msgChannel = $derived(mChannel || j.channels[0]?.key || '');
	let mText = $state('');
	$effect(() => {
		mText = (j.messages.find((m) => m.stage === msgStage && m.channel === msgChannel)?.utterances ?? []).join(
			'\n',
		);
	});
	async function saveMessages() {
		const lines = mText.split('\n');
		await write(
			() =>
				api().setStageMessages(industry, msgStage as StageKey, msgChannel as ChannelKey, lines, department),
			`Example messages for ${msgStage} · ${msgChannel} saved.`,
		);
	}

	// ---- knowledge kinds (F-47) ----
	let kStage = $state('*');
	let kKind = $state('');
	let kStore = $state('');
	let kRequired = $state(false);
	async function addKind() {
		const kind = kKind.trim();
		if (
			await write(
				() =>
					api().setStageKnowledgeKind(
						industry,
						kStage,
						kind,
						{ store_key: kStore.trim(), required: kRequired },
						department,
					),
				`Knowledge kind ${kind} saved.`,
			)
		) {
			kKind = kStore = '';
			kRequired = false;
		}
	}
	/** Load a declared kind into the form to change it (the store key is not part of the grid). */
	function editKind(stage: string, kind: string, required: boolean) {
		kStage = stage;
		kKind = kind;
		kStore = '';
		kRequired = required;
	}
	async function removeKind(stage: string, kind: string) {
		await write(
			() => api().removeStageKnowledgeKind(industry, stage, kind, undefined, department),
			`Knowledge kind ${kind} removed.`,
		);
	}
</script>

<Card
	title="Edit the template"
	sub="Stages, themes, channels, example messages and knowledge kinds of this journey. Every save is an untagged draft revision; a new tag comes from a generator Package step."
>
	<div class="stack" data-testid="template-editors">
		<fieldset class="editor-fields">
			<legend>Stages</legend>
			<div class="tbl-wrap">
				<table class="tbl dense" aria-label="Stage order">
					<thead><tr><th>#</th><th>Stage</th><th>Key</th><th>Order</th></tr></thead>
					<tbody>
						{#each stages as s, i (s.key)}
							<tr>
								<td>{i + 1}</td>
								<td>{s.label}</td>
								<td class="mono">{s.key}</td>
								<td>
									<button
										type="button"
										class="btn sm"
										disabled={i === 0}
										aria-label="Move {s.label} earlier"
										onclick={() => moveStage(i, -1)}
									>
										↑
									</button>
									<button
										type="button"
										class="btn sm"
										disabled={i === stages.length - 1}
										aria-label="Move {s.label} later"
										onclick={() => moveStage(i, 1)}
									>
										↓
									</button>
								</td>
							</tr>
						{/each}
					</tbody>
				</table>
			</div>
			<div class="form-grid">
				<div class="field">
					<label for="te-s-key">New stage key</label>
					<input id="te-s-key" class="input" placeholder="loyalty" bind:value={sKey} />
				</div>
				<div class="field">
					<label for="te-s-label">New stage label</label>
					<input id="te-s-label" class="input" bind:value={sLabel} />
				</div>
				<div class="field">
					<label for="te-s-after">After</label>
					<!-- empty value used to read "last" -->
					<Select
						id="te-s-after"
						class="input"
						options={stages.map((s) => s.key)}
						labelOf={(k) => stages.find((s) => s.key === k)?.label ?? k}
						bind:value={sAfter}
					/>
				</div>
			</div>
			<div class="field">
				<label for="te-s-desc">Description (the GS option text)</label>
				<input id="te-s-desc" class="input" bind:value={sDesc} />
			</div>
			<button type="button" class="btn" onclick={addStage}>Add stage</button>
		</fieldset>

		<fieldset class="editor-fields">
			<legend>Themes</legend>
			<div class="tbl-wrap">
				<table class="tbl dense" aria-label="Themes">
					<thead><tr><th>Theme</th><th>Key</th><th>Escalation weight (0–100)</th></tr></thead>
					<tbody>
						{#each j.themes as t (t.key)}
							<tr>
								<td>
									<input
										class="input"
										aria-label="Label of {t.key}"
										value={t.label}
										onchange={(e) => renameTheme(t.key, e)}
									/>
								</td>
								<td class="mono">{t.key}</td>
								<td>
									<input
										class="input weight"
										type="number"
										min="0"
										max="100"
										step="1"
										aria-label="Escalation weight of {t.key}"
										value={stagedWeight(Math.round(t.escalation_weight * 100), pendingWeights, t.key)}
										oninput={(e) => stageWeight(t.key, e)}
									/>
								</td>
							</tr>
						{/each}
					</tbody>
				</table>
			</div>
			<div class="form-grid">
				<div class="field">
					<label for="te-t-key">New theme key</label>
					<input id="te-t-key" class="input" placeholder="waiting" bind:value={tKey} />
				</div>
				<div class="field">
					<label for="te-t-label">New theme label</label>
					<input id="te-t-label" class="input" bind:value={tLabel} />
				</div>
				<div class="field">
					<label for="te-t-w">Escalation weight (0–100)</label>
					<input id="te-t-w" class="input" type="number" min="0" max="100" step="1" bind:value={tWeight} />
				</div>
			</div>
			<button type="button" class="btn" onclick={addTheme}>Add theme</button>
		</fieldset>

		<fieldset class="editor-fields">
			<legend>Channels for {j.label}</legend>
			<div class="tbl-wrap">
				<table class="tbl dense" aria-label="Channel status">
					<thead><tr><th>Channel</th><th>Status</th><th>Note</th></tr></thead>
					<tbody>
						{#each j.channels as c (c.key)}
							<tr>
								<td>{c.label}</td>
								<td>
									<Select
										class="input"
										ariaLabel="Status of {c.label}"
										value={stagedChannel(c.status, pendingChannels, c.key)}
										options={[...STATUSES]}
										labelOf={(s) => s.replace('_', ' ')}
										onchange={(v) => stageChannel(c.key, v)}
									/>
								</td>
								<td class="muted">{c.note || '—'}</td>
							</tr>
						{/each}
					</tbody>
				</table>
			</div>
			<div class="toolbar">
				<button type="button" class="btn primary" disabled={pendingCount === 0} onclick={saveEdits}>
					{pendingCount === 0 ? 'Save' : `Save ${pendingCount} change${pendingCount === 1 ? '' : 's'}`}
				</button>
				<button type="button" class="btn" disabled={pendingCount === 0} onclick={undoEdits}>Undo</button>
				<span class="muted">
					{pendingCount === 0
						? 'Weights and channel statuses change only when you Save them here.'
						: `${pendingCount} staged: nothing is sent until Save.`}
				</span>
			</div>
		</fieldset>

		<fieldset class="editor-fields">
			<legend>Example messages</legend>
			<div class="form-grid">
				<div class="field">
					<label for="te-m-stage">Stage</label>
					<Select
						id="te-m-stage"
						class="input"
						options={stages.map((s) => s.key)}
						labelOf={(k) => stages.find((s) => s.key === k)?.label ?? k}
						bind:value={mStage}
					/>
				</div>
				<div class="field">
					<label for="te-m-ch">Channel</label>
					<Select
						id="te-m-ch"
						class="input"
						options={j.channels.map((c) => c.key)}
						labelOf={(k) => j.channels.find((c) => c.key === k)?.label ?? k}
						bind:value={mChannel}
					/>
				</div>
			</div>
			<div class="field">
				<label for="te-m-text">One customer message per line (at most 50, 500 characters each)</label>
				<textarea id="te-m-text" class="input" rows="5" bind:value={mText}></textarea>
			</div>
			<button type="button" class="btn" onclick={saveMessages}>Save messages</button>
		</fieldset>

		<fieldset class="editor-fields">
			<legend>Knowledge kinds</legend>
			<div class="tbl-wrap">
				<table class="tbl dense" aria-label="Knowledge kinds">
					<thead><tr><th>Stage</th><th>Kind</th><th>Required</th><th></th></tr></thead>
					<tbody>
						{#each j.knowledge_kinds as k (`${k.stage}|${k.kind}`)}
							<tr>
								<td class="mono">{k.stage}</td>
								<td class="mono">{k.kind}</td>
								<td>
									<button
										type="button"
										class="btn sm"
										title="Edit {k.kind}"
										onclick={() => editKind(k.stage, k.kind, k.required)}
									>
										{k.required ? 'required' : 'optional'}
									</button>
								</td>
								<td>
									<button
										type="button"
										class="btn sm"
										aria-label="Remove {k.kind} from {k.stage}"
										onclick={() => removeKind(k.stage, k.kind)}
									>
										Remove
									</button>
								</td>
							</tr>
						{:else}
							<tr><td colspan="4" class="muted">No knowledge kinds declared.</td></tr>
						{/each}
					</tbody>
				</table>
			</div>
			<div class="form-grid">
				<div class="field">
					<label for="te-k-stage">Stage</label>
					<Select
						id="te-k-stage"
						class="input"
						options={['*', ...stages.map((s) => s.key)]}
						labelOf={(k) => (k === '*' ? 'every stage (*)' : (stages.find((s) => s.key === k)?.label ?? k))}
						bind:value={kStage}
					/>
				</div>
				<div class="field">
					<label for="te-k-kind">Kind</label>
					<input id="te-k-kind" class="input" placeholder="policy.returns" bind:value={kKind} />
				</div>
				<div class="field">
					<label for="te-k-store">Store key</label>
					<input id="te-k-store" class="input" placeholder="returns_policy" bind:value={kStore} />
				</div>
			</div>
			<label class="row">
				<input type="checkbox" bind:checked={kRequired} /> Required (a lower layer can make an optional kind required,
				never the reverse)
			</label>
			<button type="button" class="btn" onclick={addKind}>Save knowledge kind</button>
		</fieldset>
	</div>
</Card>

<style>
	.weight {
		width: 90px;
	}
</style>

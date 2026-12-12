<script lang="ts">
	import type {
		RuleComparison,
		RuleCondition,
		RuleFact,
		RuleDefinition,
		RuleOperand,
	} from '$lib/api/types/release';
	import Select from '$lib/ui/Select.svelte';
	import RuleConditionEditor from './RuleConditionEditor.svelte';
	let {
		condition = $bindable(),
		facts,
		values,
		path = 'Condition',
		depth = 0,
	}: {
		condition: RuleCondition;
		facts: RuleFact[];
		values: RuleDefinition['values'];
		path?: string;
		depth?: number;
	} = $props();
	const compare = (): RuleCondition => ({
		kind: 'compare',
		left: { kind: 'fact', key: facts[0]?.key ?? '' },
		op: 'eq',
		right: { kind: 'literal', value: '' },
	});
	function kind(next: string) {
		condition = next === 'compare' ? compare() : { kind: next as 'all' | 'any', conditions: [compare()] };
	}
	function rightKind(next: string) {
		if (condition.kind !== 'compare') return;
		condition.right =
			next === 'literal' ? { kind: 'literal', value: '' } : { kind: 'value', key: values[0]?.key ?? '' };
	}
	function leftKind(next: string) {
		if (condition.kind !== 'compare') return;
		condition.left = {
			kind: next as 'fact' | 'days_since' | 'months_since',
			key: 'key' in condition.left ? condition.left.key : (facts[0]?.key ?? ''),
		};
	}
	const keyOf = (operand: RuleOperand) => ('key' in operand ? operand.key : '');
	const KINDS: RuleCondition['kind'][] = ['compare', 'all', 'any'];
	const LEFT_KINDS: RuleOperand['kind'][] = ['fact', 'days_since', 'months_since'];
	const OPS: RuleComparison[] = ['eq', 'ne', 'lt', 'lte', 'gt', 'gte', 'in', 'not_in'];
	const OP_LABEL: Record<RuleComparison, string> = {
		eq: 'equals',
		ne: 'does not equal',
		lt: 'less than',
		lte: 'at most',
		gt: 'greater than',
		gte: 'at least',
		in: 'is in list',
		not_in: 'is not in list',
	};
	const RIGHT_KINDS: RuleOperand['kind'][] = ['literal', 'value'];
</script>

<fieldset class="condition">
	<legend>{path}</legend>
	<label>
		Match
		<!-- `all` / `any` only appear below the nesting limit (they used to be shown disabled) -->
		<Select
			class="input"
			ariaLabel="{path} match"
			options={depth >= 7 ? KINDS.filter((k) => k === 'compare') : KINDS}
			labelOf={(k) => (k === 'compare' ? 'One comparison' : k === 'all' ? 'All conditions' : 'Any condition')}
			value={condition.kind}
			onchange={(k) => kind(k)}
		/>
	</label>
	{#if condition.kind === 'compare'}
		<div class="row">
			<label>
				Read as<Select
					class="input"
					ariaLabel="{path} read as"
					options={LEFT_KINDS}
					labelOf={(k) =>
						k === 'fact' ? 'Fact value' : k === 'days_since' ? 'Days since date' : 'Months since date'}
					value={condition.left.kind}
					onchange={(k) => leftKind(k)}
				/>
			</label>
			<label>
				<!-- the empty value shows nothing; it used to read “Choose fact” -->
				Fact<Select
					class="input"
					ariaLabel="{path} fact"
					options={facts.map((f) => f.key)}
					labelOf={(k) => facts.find((f) => f.key === k)?.label || k}
					value={keyOf(condition.left)}
					onchange={(v) => {
						if (condition.kind === 'compare' && 'key' in condition.left) condition.left.key = v;
					}}
					required
				/>
			</label>
			<label>
				Comparison<Select
					class="input"
					ariaLabel="{path} comparison"
					options={OPS}
					labelOf={(o) => OP_LABEL[o]}
					bind:value={condition.op}
				/>
			</label>
		</div>
		<div class="row">
			<label>
				<!-- “Your threshold” only appears when thresholds exist (it used to be shown disabled) -->
				Compare with<Select
					class="input"
					ariaLabel="{path} compare with"
					options={values.length ? RIGHT_KINDS : RIGHT_KINDS.filter((k) => k === 'literal')}
					labelOf={(k) => (k === 'literal' ? 'Fixed value' : 'Your threshold')}
					value={condition.right.kind}
					onchange={(k) => rightKind(k)}
				/>
			</label>
			{#if condition.right.kind === 'literal'}
				<label>
					Value<input
						class="input"
						aria-label="{path} value"
						maxlength="280"
						bind:value={condition.right.value}
					/>
				</label>
			{:else if 'key' in condition.right}
				<label>
					<!-- the empty value shows nothing; it used to read “Choose threshold” -->
					Threshold<Select
						class="input"
						ariaLabel="{path} threshold"
						options={values.map((v) => v.key)}
						labelOf={(k) => values.find((v) => v.key === k)?.label || k}
						bind:value={condition.right.key}
						required
					/>
				</label>
			{/if}
		</div>
	{:else}
		{#each condition.conditions as child, i (i)}
			<RuleConditionEditor
				bind:condition={condition.conditions[i]!}
				{facts}
				{values}
				path="{path}.{i + 1}"
				depth={depth + 1}
			/>
			<button
				type="button"
				class="btn sm"
				disabled={condition.conditions.length === 1}
				onclick={() => {
					if (condition.kind !== 'compare') condition.conditions.splice(i, 1);
				}}
			>
				Remove {path}.{i + 1}
			</button>
		{/each}
		<button
			type="button"
			class="btn sm"
			disabled={condition.conditions.length >= 16}
			onclick={() => {
				if (condition.kind !== 'compare') condition.conditions.push(compare());
			}}
		>
			Add condition to {path}
		</button>
	{/if}
</fieldset>

<style>
	.condition {
		display: grid;
		gap: 10px;
		border: 1px solid var(--line);
		border-radius: var(--r);
		padding: 12px;
		min-width: 0;
	}
	.row {
		display: flex;
		gap: 10px;
		flex-wrap: wrap;
	}
	label {
		display: grid;
		gap: 4px;
		flex: 1;
		min-width: 120px;
	}
</style>

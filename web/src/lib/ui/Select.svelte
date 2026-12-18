<script lang="ts" generics="T">
	// One dropdown for the whole console: it takes typed text and narrows the options to the ones whose label or
	// value contains it, case-insensitively. It never lets an enumerated control hold a value the server would
	// refuse: text that matches no option is reverted on blur (with a hint) unless `allowCustom`, which is for
	// fields whose value is genuinely free-form (a model identifier, a new tag name).
	//
	// The value keeps the caller's type: `keyOf` defaults to identity, so `bind:value` on a `number[]` still
	// yields numbers; `labelOf` is only what is shown and typed against.
	let {
		value = $bindable(),
		options,
		keyOf = (o: T) => o,
		labelOf = (o: T) => String(o),
		onchange,
		disabled = false,
		id,
		name,
		ariaLabel,
		testid,
		class: klass = 'input',
		required = false,
		title,
		placeholder = 'Type to filter',
		allowCustom = false,
		disabledOf = () => false,
		invalid = false,
		revertHint = 'No matching option — kept the previous value',
	}: {
		value?: T;
		options: T[];
		keyOf?: (o: T) => T;
		labelOf?: (o: T) => string;
		onchange?: (v: T) => void;
		disabled?: boolean;
		id?: string;
		name?: string;
		ariaLabel?: string;
		testid?: string;
		class?: string;
		required?: boolean;
		title?: string;
		placeholder?: string;
		allowCustom?: boolean;
		/** An option that is shown but cannot be chosen (a provider that cannot serve this use). */
		disabledOf?: (o: T) => boolean;
		/** The bound value is not one the field accepts (`aria-invalid`, set by the caller's own validation). */
		invalid?: boolean;
		revertHint?: string;
	} = $props();

	const base = $derived(id ?? name ?? 'select');
	const listId = $derived(`${base}-list`);
	const hintId = $derived(`${base}-hint`);

	let q = $state('');
	let typed = $state(false);
	let open = $state(false);
	let active = $state(-1);
	let refused = $state(false);

	const selected = $derived(options.find((o) => keyOf(o) === value));
	const text = $derived(selected !== undefined ? labelOf(selected) : value == null ? '' : String(value));
	const shown = $derived(
		typed
			? options.filter((o) => {
					const needle = q.trim().toLowerCase();
					return (
						needle === '' ||
						labelOf(o).toLowerCase().includes(needle) ||
						String(keyOf(o) ?? '')
							.toLowerCase()
							.includes(needle)
					);
				})
			: options,
	);

	// While the user is not typing, the input shows the selected option's label again (after a commit, a revert,
	// or a value changed from outside). `$effect` keeps the two in step without a second source of truth.
	$effect(() => {
		if (!typed) q = text;
	});

	function commit(o: T) {
		if (disabledOf(o)) return;
		value = keyOf(o) as never;
		onchange?.(keyOf(o));
		typed = false;
		open = false;
		active = -1;
		refused = false;
	}

	function commitCustom(raw: string) {
		value = raw as T;
		onchange?.(raw as T);
		typed = false;
		open = false;
		active = -1;
		refused = false;
	}

	function blur() {
		open = false;
		active = -1;
		if (!typed) return;
		const needle = q.trim().toLowerCase();
		const exact = options.find(
			(o) => labelOf(o).toLowerCase() === needle || String(keyOf(o) ?? '').toLowerCase() === needle,
		);
		if (exact !== undefined) return commit(exact);
		if (allowCustom) return commitCustom(q.trim());
		refused = true;
		typed = false;
	}

	function keydown(e: KeyboardEvent) {
		if (e.key === 'ArrowDown' || e.key === 'ArrowUp') {
			e.preventDefault();
			open = true;
			if (!shown.length) return;
			const step = e.key === 'ArrowDown' ? 1 : -1;
			active = (active + step + shown.length) % shown.length;
		} else if (e.key === 'Enter') {
			const pick = open && active >= 0 ? shown[active] : undefined;
			if (pick !== undefined) {
				e.preventDefault();
				commit(pick);
			}
		} else if (e.key === 'Escape') {
			open = false;
			active = -1;
			typed = false;
		}
	}
</script>

<div class="filterable-select">
	<input
		{id}
		{name}
		type="text"
		role="combobox"
		aria-autocomplete="list"
		aria-expanded={open}
		aria-controls={listId}
		aria-label={ariaLabel}
		aria-required={required}
		aria-invalid={invalid ? 'true' : undefined}
		aria-describedby={refused ? hintId : undefined}
		aria-activedescendant={open && active >= 0 ? `${listId}-${active}` : undefined}
		{title}
		{disabled}
		placeholder={typed ? q : placeholder}
		class={klass}
		data-testid={testid}
		autocomplete="off"
		bind:value={q}
		onfocus={() => (open = true)}
		oninput={() => {
			typed = true;
			open = true;
			refused = false;
			active = shown.length ? 0 : -1;
		}}
		onkeydown={keydown}
		onblur={blur}
	/>
	{#if open && shown.length > 0}
		<!-- Static name: a listbox label containing the input's label duplicates the combobox's
		     accessible name (strict-mode getByLabel(ariaLabel) matches both). -->
		<ul id={listId} role="listbox" class="menu" aria-label="Select options">
			{#each shown as o, i (String(keyOf(o) ?? i))}
				<!-- `mousedown` + preventDefault, so the input does not blur (and revert) before the click lands. -->
				<li
					id="{listId}-{i}"
					role="option"
					aria-selected={keyOf(o) === value}
					aria-disabled={disabledOf(o) ? 'true' : undefined}
					class:active={i === active}
					class:unavailable={disabledOf(o)}
					onmousedown={(e) => {
						e.preventDefault();
						commit(o);
					}}
				>
					{labelOf(o)}
				</li>
			{/each}
		</ul>
	{/if}
	{#if refused}
		<p class="hint" id={hintId} role="status">{revertHint}</p>
	{/if}
</div>

<style>
	.filterable-select {
		position: relative;
		display: inline-block;
	}
	.menu {
		position: absolute;
		z-index: 20;
		left: 0;
		right: 0;
		top: 100%;
		margin: 0.15rem 0 0;
		padding: 0.15rem;
		list-style: none;
		max-height: 16rem;
		overflow-y: auto;
		background: var(--surface, #fff);
		color: inherit;
		border: 1px solid var(--border, #c9ccd1);
		border-radius: 0.35rem;
		box-shadow: 0 6px 18px rgb(0 0 0 / 12%);
	}
	.menu li.active,
	.menu li:hover {
		background: var(--accent-weak, #eef2f8);
	}
	.menu li {
		padding: 0.3rem 0.5rem;
		cursor: pointer;
	}
	.menu li.unavailable {
		cursor: not-allowed;
		opacity: 0.55;
	}
	.hint {
		margin: 0.15rem 0 0;
		font-size: 0.8rem;
		color: var(--danger, #a4342a);
	}
</style>

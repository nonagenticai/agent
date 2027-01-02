// Surface template authoring helpers (web presence A2UI): the pure half of the admin editor and preview.
//
// A template is design content validated by the agent API (`crates/agent-api/src/interaction/surface_template.rs`)
// against the vendored Basic Catalog. The checks here mirror that validator closely so the editor can name a
// problem before the save, while the server remains the authority: a 422 `invalid_surface_template` message is
// shown verbatim beside the form. The preview renderer (`render.ts`) matches the public widget's
// `webchat_surface.js` semantics — Basic Catalog components as DOM nodes only, `@path` bindings against the data
// model, literal https(s) URLs, action `{event:{name, context?}}` — without depending on the Rust-served asset.
import type { SurfaceSlot, SurfaceSlotType, SurfaceTemplate } from '../api/types/interaction';

export const SURFACE_CATALOG_ID = 'https://a2ui.org/specification/v1_0/catalogs/basic/catalog.json';
export const MAX_TEMPLATES = 32;
export const MAX_COMPONENTS = 64;
export const MAX_SLOTS = 16;
export const MAX_TEMPLATE_BYTES = 32 * 1024;
export const MAX_STRING_SLOT_CHARS = 200;
export const MAX_DESCRIPTION_CHARS = 200;
export const MAX_ENUM_VALUES = 32;
export const MAX_ID_CHARS = 128;
export const MAX_ACTION_NAME_CHARS = 64;

export const SLOT_TYPES: readonly SurfaceSlotType[] = ['integer', 'number', 'boolean', 'string', 'enum'];

/** The components the console preview renders (matching the public widget's Basic Catalog subset). */
export const PREVIEW_COMPONENTS = [
	'Card',
	'Column',
	'Row',
	'List',
	'Text',
	'Button',
	'Image',
	'Icon',
	'Divider',
	'TextField',
	'CheckBox',
	'ChoicePicker',
	'Slider',
	'Tabs',
] as const;

type ComponentPropRule = { enum?: readonly string[] };
type ComponentRule = { required: readonly string[]; props: Record<string, ComponentPropRule> };

/**
 * The inline schema summary of every Basic Catalog component (from `assets/a2ui/basic-v1.catalog.json`): the
 * required property names and per-property inline enums the server validator reads. `weight` and the spec's
 * common properties are allowed on every component.
 */
export const BASIC_COMPONENTS: Record<string, ComponentRule> = {
	Text: {
		required: ['component', 'text'],
		props: { text: {}, variant: { enum: ['caption', 'body'] } },
	},
	Image: {
		required: ['component', 'url'],
		props: {
			url: {},
			description: {},
			fit: { enum: ['contain', 'cover', 'fill', 'none', 'scaleDown'] },
			variant: {
				enum: ['icon', 'avatar', 'smallFeature', 'mediumFeature', 'largeFeature', 'header'],
			},
		},
	},
	Icon: { required: ['component', 'name'], props: { name: {} } },
	Video: { required: ['component', 'url'], props: { url: {}, posterUrl: {} } },
	AudioPlayer: { required: ['component', 'url'], props: { url: {}, description: {} } },
	Row: {
		required: ['component', 'children'],
		props: {
			children: {},
			justify: { enum: ['center', 'end', 'spaceAround', 'spaceBetween', 'spaceEvenly', 'start', 'stretch'] },
			align: { enum: ['start', 'center', 'end', 'stretch'] },
		},
	},
	Column: {
		required: ['component', 'children'],
		props: {
			children: {},
			justify: { enum: ['start', 'center', 'end', 'spaceBetween', 'spaceAround', 'spaceEvenly', 'stretch'] },
			align: { enum: ['center', 'end', 'start', 'stretch'] },
		},
	},
	List: {
		required: ['component', 'children'],
		props: {
			children: {},
			direction: { enum: ['vertical', 'horizontal'] },
			align: { enum: ['start', 'center', 'end', 'stretch'] },
		},
	},
	Card: { required: ['component', 'child'], props: { child: {} } },
	Tabs: { required: ['component', 'tabs'], props: { tabs: {} } },
	Modal: { required: ['component', 'trigger', 'content'], props: { trigger: {}, content: {} } },
	Divider: { required: ['component'], props: { axis: { enum: ['horizontal', 'vertical'] } } },
	Button: {
		required: ['component', 'child', 'action'],
		props: { child: {}, variant: { enum: ['default', 'primary', 'borderless'] }, action: {} },
	},
	TextField: {
		required: ['component', 'label', 'value'],
		props: {
			label: {},
			value: {},
			placeholder: {},
			variant: { enum: ['longText', 'number', 'shortText', 'obscured'] },
		},
	},
	CheckBox: { required: ['component', 'label', 'value'], props: { label: {}, value: {} } },
	ChoicePicker: {
		required: ['component', 'options', 'value'],
		props: {
			label: {},
			variant: { enum: ['multipleSelection', 'mutuallyExclusive'] },
			options: {},
			value: {},
			displayStyle: { enum: ['checkbox', 'chips'] },
			filterable: {},
		},
	},
	Slider: {
		required: ['component', 'value', 'max'],
		props: { label: {}, min: {}, max: {}, value: {}, steps: {} },
	},
	DateTimeInput: {
		required: ['component', 'value'],
		props: { value: {}, enableDate: {}, enableTime: {}, min: {}, max: {}, label: {} },
	},
};

const COMMON_PROPS = new Set([
	'component',
	'id',
	'weight',
	'@catalogId',
	'@accessibility',
	'@metadata',
	'@checks',
]);
const URL_PROPS = new Set(['url', 'src', 'href', 'posterUrl', 'imageUrl']);
const REF_PROPS = new Set(['child', 'children', 'trigger', 'content']);
const CONTROL = /[\u0000-\u001f\u007f-\u009f]/;

export type JsonObject = Record<string, unknown>;

export function isObject(v: unknown): v is JsonObject {
	return !!v && typeof v === 'object' && !Array.isArray(v);
}

const charCount = (s: string) => Array.from(s).length;

/** `^[a-z][a-z0-9_]{0,63}$` — the template key (also the surface id). */
export function validKey(key: string): boolean {
	return /^[a-z][a-z0-9_]{0,63}$/.test(key);
}

/** `^[a-z][a-z0-9_]{0,31}$` — a slot name. */
export function validSlotName(name: string): boolean {
	return /^[a-z][a-z0-9_]{0,31}$/.test(name);
}

const KEY_ERROR =
	'A template key starts with a lower-case letter and uses up to 64 lower-case letters, digits or underscores.';
const DESCRIPTION_ERROR = `A template description is at most ${MAX_DESCRIPTION_CHARS} characters.`;

/** The range a stored slot bound must fall in: `[-2^63, 2^63)`. The upper bound is strict because `i64::MAX as f64`
 * rounds up to `2^63`; mirrors `whole_int` in `surface_template.rs`. */
const I64_MIN = -(2 ** 63);
const I64_MAX_EXCLUSIVE = 2 ** 63;
const SLOT_BOUND_ERROR =
	'a slot bound must be a whole number: the stored template stores bounds as integers only';

/** A stored slot bound is whole and inside `i64`; `-0` is whole. */
function wholeBound(value: number): boolean {
	return Number.isInteger(value) && value >= I64_MIN && value < I64_MAX_EXCLUSIVE;
}

/** The slot rule errors, mirroring `validate_slot` in `surface_template.rs` (without the slot-name prefix). */
export function validateSlot(slot: SurfaceSlot): string[] {
	const errors: string[] = [];
	const min = slot.min;
	const max = slot.max;
	const hasMaxLength = slot.max_length != null;
	const hasValues = Array.isArray(slot.values) && slot.values.length > 0;
	if (min != null && !Number.isFinite(min)) errors.push('a bound must be a finite number');
	if (max != null && !Number.isFinite(max)) errors.push('a bound must be a finite number');
	if (min != null && max != null && Number.isFinite(min) && Number.isFinite(max) && min > max) {
		errors.push('min is above max');
	}
	const hasNonWholeBound = [min, max].some(
		(bound) => bound != null && Number.isFinite(bound) && !wholeBound(bound),
	);
	switch (slot.type) {
		case 'integer':
			if (hasMaxLength || hasValues) errors.push('an integer slot takes min/max only');
			if (hasNonWholeBound) errors.push(SLOT_BOUND_ERROR);
			break;
		case 'number':
			if (hasMaxLength || hasValues) errors.push('a number slot takes min/max only');
			if (hasNonWholeBound) errors.push(SLOT_BOUND_ERROR);
			break;
		case 'boolean':
			if (min != null || max != null || hasMaxLength || hasValues) {
				errors.push('a boolean slot declares no bounds or values');
			}
			break;
		case 'string':
			if (min != null || max != null || hasValues) errors.push('a string slot takes max_length only');
			if (hasMaxLength) {
				const n = slot.max_length;
				if (n == null || !Number.isInteger(n) || n < 1 || n > MAX_STRING_SLOT_CHARS) {
					errors.push(`a string slot's max_length is 1..=${MAX_STRING_SLOT_CHARS}`);
				}
			}
			break;
		case 'enum': {
			if (min != null || max != null || hasMaxLength) errors.push('an enum slot takes values only');
			const values = Array.isArray(slot.values) ? slot.values : [];
			if (values.length < 1 || values.length > MAX_ENUM_VALUES) {
				errors.push(`an enum slot declares 1..=${MAX_ENUM_VALUES} values`);
			}
			const seen = new Set<string>();
			for (const value of values) {
				if (typeof value !== 'string' || value.length === 0 || charCount(value) > 64 || CONTROL.test(value)) {
					errors.push('an enum value is 1..=64 characters with no control characters');
					continue;
				}
				if (seen.has(value)) errors.push(`the enum value ${JSON.stringify(value)} is declared twice`);
				else seen.add(value);
			}
			break;
		}
		default:
			errors.push('unknown slot type');
	}
	return errors;
}

function bindingPath(value: unknown): string | undefined {
	if (isObject(value) && typeof value['@path'] === 'string') return value['@path'];
	return undefined;
}

function checkBindings(
	value: unknown,
	property: string,
	id: string,
	slots: Record<string, SurfaceSlot>,
	errors: string[],
): void {
	if (Array.isArray(value)) {
		for (const item of value) checkBindings(item, property, id, slots, errors);
		return;
	}
	if (!isObject(value)) return;
	if (typeof value['@path'] === 'string') {
		const path = value['@path'];
		const slot = path.startsWith('/') && !path.slice(1).includes('/') ? path.slice(1) : null;
		if (slot === null) {
			errors.push(`component ${id}: ${property} binds ${JSON.stringify(path)}; a v1 binding is "/<slot>"`);
		} else if (!Object.prototype.hasOwnProperty.call(slots, slot)) {
			errors.push(`component ${id}: ${property} binds ${path}, which is not a declared slot`);
		}
	}
	if (Object.prototype.hasOwnProperty.call(value, '@call')) {
		errors.push(`component ${id}: ${property} calls a function; a v1 template binds a slot only`);
	}
	for (const child of Object.values(value)) checkBindings(child, property, id, slots, errors);
}

function collectRefs(
	component: JsonObject,
	id: string,
	slots: Record<string, SurfaceSlot>,
	errors: string[],
): string[] {
	const refs: string[] = [];
	for (const [property, value] of Object.entries(component)) {
		if (property === 'component') continue;
		if (URL_PROPS.has(property)) {
			const path = bindingPath(value);
			if (path !== undefined) {
				errors.push(
					`component ${id}: ${property} is a literal; a slot cannot put a URL in front of the visitor (${path})`,
				);
			}
		}
		checkBindings(value, property, id, slots, errors);
		if (!REF_PROPS.has(property)) continue;
		if (typeof value === 'string') {
			refs.push(value);
		} else if (Array.isArray(value)) {
			for (const item of value) {
				if (typeof item === 'string') refs.push(item);
				else {
					errors.push(`component ${id}: ${property} names component ids`);
					break;
				}
			}
		} else {
			errors.push(`component ${id}: ${property} names component ids`);
		}
	}
	return refs;
}

function validateAction(component: JsonObject, id: string, errors: string[]): void {
	if (!Object.prototype.hasOwnProperty.call(component, 'action')) return;
	const action = component.action;
	if (!isObject(action)) {
		errors.push(`component ${id}: action is an object`);
		return;
	}
	if (Object.prototype.hasOwnProperty.call(action, 'function')) {
		errors.push(`component ${id}: a v1 template dispatches an event, not a renderer function`);
	}
	if (!Object.prototype.hasOwnProperty.call(action, 'event')) {
		errors.push(`component ${id}: action requires event`);
		return;
	}
	const event = action.event;
	if (!isObject(event)) {
		errors.push(`component ${id}: action.event is an object`);
		return;
	}
	const name = event.name;
	const present = typeof name === 'string' ? name.trim().length > 0 : name !== undefined && name !== null;
	if (!present) errors.push(`component ${id}: action.event requires a non-empty name`);
	if (typeof name === 'string' && charCount(name) > MAX_ACTION_NAME_CHARS) {
		errors.push(`component ${id}: an action name is at most ${MAX_ACTION_NAME_CHARS} characters`);
	}
}

function validateGraph(
	order: string[],
	refsByComponent: Map<string, string[]>,
	referenced: Set<string>,
	errors: string[],
): void {
	for (const [id, refs] of refsByComponent) {
		for (const r of refs) {
			if (!refsByComponent.has(r)) {
				errors.push(`component ${id}: child ${r} is not a component of this template`);
			}
		}
	}
	if (!refsByComponent.has('root')) {
		errors.push('A template has one component with id "root".');
		return;
	}
	if (referenced.has('root')) {
		errors.push("component root is referenced by another component; root is the surface's child");
	}
	const roots = order.filter((id) => !referenced.has(id));
	if (roots.length !== 1 || roots[0] !== 'root') {
		errors.push(`exactly one component is unreferenced and it is root; found ${JSON.stringify(roots)}`);
	}
	const state = new Map<string, 0 | 1 | 2>();
	state.set('root', 1);
	const stack: [string, number][] = [['root', 0]];
	while (stack.length) {
		const frame = stack[stack.length - 1];
		if (!frame) break;
		const [id, next] = frame;
		const refs = refsByComponent.get(id) ?? [];
		if (next >= refs.length) {
			state.set(id, 2);
			stack.pop();
			continue;
		}
		frame[1] = next + 1;
		const child = refs[next];
		if (child === undefined) continue;
		const st = state.get(child);
		if (st === 1) {
			errors.push(`component ${id}: child ${child} makes a cycle`);
			return;
		}
		if (st === 2) continue;
		state.set(child, 1);
		stack.push([child, 0]);
	}
	const unreached = order.filter((id) => state.get(id) !== 2);
	if (unreached.length) {
		errors.push(`every component is reachable from root; unreachable: ${unreached.join(', ')}`);
	}
}

function validateComponents(template: SurfaceTemplate, errors: string[]): void {
	if (!Array.isArray(template.components)) {
		errors.push('Components must be a JSON array of component objects.');
		return;
	}
	if (template.components.length === 0 || template.components.length > MAX_COMPONENTS) {
		errors.push(`A template declares 1..=${MAX_COMPONENTS} components.`);
		return;
	}
	const slots = template.slots ?? {};
	const order: string[] = [];
	const refsByComponent = new Map<string, string[]>();
	const referenced = new Set<string>();
	const seen = new Set<string>();
	for (const raw of template.components) {
		if (!isObject(raw)) {
			errors.push('A component is a JSON object.');
			continue;
		}
		const rawId = raw.id;
		if (typeof rawId !== 'string' || rawId.trim().length === 0) {
			errors.push('A component has a non-empty id.');
			continue;
		}
		const id = rawId.trim();
		if (charCount(id) > MAX_ID_CHARS) {
			errors.push(`component id ${id}: at most ${MAX_ID_CHARS} characters`);
		}
		if (seen.has(id)) {
			errors.push(`component id ${id} is declared twice`);
			continue;
		}
		seen.add(id);
		const name = typeof raw.component === 'string' && raw.component ? raw.component : null;
		if (!name) {
			errors.push(`component ${id}: a component names its catalog component`);
			continue;
		}
		const rule = BASIC_COMPONENTS[name];
		if (!rule) {
			errors.push(`component ${id}: ${name} is not in the Basic Catalog`);
			continue;
		}
		for (const required of rule.required) {
			if (!Object.prototype.hasOwnProperty.call(raw, required)) {
				errors.push(`component ${id}: ${name} requires ${required}`);
			}
		}
		for (const property of Object.keys(raw)) {
			if (!COMMON_PROPS.has(property) && !Object.prototype.hasOwnProperty.call(rule.props, property)) {
				errors.push(`component ${id}: ${name} has no property ${property}`);
			}
		}
		for (const [property, propRule] of Object.entries(rule.props)) {
			if (!propRule.enum) continue;
			const value = raw[property];
			if (typeof value === 'string' && !propRule.enum.includes(value)) {
				errors.push(`component ${id}: ${property} must be one of ${propRule.enum.join(', ')}`);
			}
		}
		validateAction(raw, id, errors);
		const refs = collectRefs(raw, id, slots, errors);
		for (const r of refs) referenced.add(r);
		refsByComponent.set(id, refs);
		order.push(id);
	}
	if (order.length) validateGraph(order, refsByComponent, referenced, errors);
}

/**
 * Validate a template against the server's rules; returns every problem found (a save is offered only when this
 * list is empty). Mirrors `validate` in `surface_template.rs`.
 */
export function validateTemplate(template: SurfaceTemplate): string[] {
	const errors: string[] = [];
	if (!template || !isObject(template)) return ['Unreadable template.'];
	let size = 0;
	try {
		size = new TextEncoder().encode(JSON.stringify(template)).length;
	} catch {
		errors.push('Unreadable template.');
	}
	if (size > MAX_TEMPLATE_BYTES) {
		errors.push(`A surface template is at most ${MAX_TEMPLATE_BYTES} bytes; this one is ${size}.`);
	}
	if (typeof template.key !== 'string' || !validKey(template.key)) errors.push(KEY_ERROR);
	if (typeof template.description !== 'string') errors.push(DESCRIPTION_ERROR);
	else if (charCount(template.description) > MAX_DESCRIPTION_CHARS) errors.push(DESCRIPTION_ERROR);
	if (template.catalog !== SURFACE_CATALOG_ID) {
		errors.push(`A template's catalog must be the Basic Catalog (${SURFACE_CATALOG_ID}).`);
	}
	const slots = template.slots ?? {};
	if (!isObject(slots)) {
		errors.push('slots must be a JSON object.');
	} else {
		const names = Object.keys(slots);
		if (names.length > MAX_SLOTS) errors.push(`A template declares at most ${MAX_SLOTS} slots.`);
		for (const name of names) {
			if (!validSlotName(name)) {
				errors.push(
					`slot ${name}: a slot name starts with a lower-case letter and uses up to 32 lower-case letters, digits or underscores`,
				);
			}
			const slot = slots[name];
			if (!slot) continue;
			for (const error of validateSlot(slot)) errors.push(`slot ${name}: ${error}`);
		}
	}
	validateComponents(template, errors);
	return errors;
}

/** Fill the defaults `SurfaceTemplate` serializes with (description, catalog, slots, components array). */
export function normalizeTemplate(input: {
	key?: string;
	description?: string;
	catalog?: string;
	slots?: Record<string, SurfaceSlot>;
	components?: unknown[];
}): SurfaceTemplate {
	return {
		key: typeof input.key === 'string' ? input.key.trim() : '',
		description: typeof input.description === 'string' ? input.description : '',
		catalog: input.catalog === undefined ? SURFACE_CATALOG_ID : input.catalog,
		slots: input.slots && isObject(input.slots) ? input.slots : {},
		components: Array.isArray(input.components) ? input.components : [],
	};
}

// ---- the form draft ------------------------------------------------------------------------------------------------

/** One slot row in the editor form (bounds and enum values kept as typed text). */
export interface SlotDraft {
	name: string;
	type: SurfaceSlotType;
	required: boolean;
	min: string;
	max: string;
	max_length: string;
	/** Comma-separated enum values. */
	values: string;
}

export function emptySlotDraft(): SlotDraft {
	return { name: '', type: 'string', required: false, min: '', max: '', max_length: '', values: '' };
}

export function slotToDraft(name: string, slot: SurfaceSlot): SlotDraft {
	return {
		name,
		type: slot.type,
		required: !!slot.required,
		min: slot.min == null ? '' : String(slot.min),
		max: slot.max == null ? '' : String(slot.max),
		max_length: slot.max_length == null ? '' : String(slot.max_length),
		values: Array.isArray(slot.values) ? slot.values.join(', ') : '',
	};
}

export function slotsToDrafts(slots: Record<string, SurfaceSlot> | undefined): SlotDraft[] {
	return Object.entries(slots ?? {})
		.sort(([a], [b]) => a.localeCompare(b))
		.map(([name, slot]) => slotToDraft(name, slot));
}

function parseNumberField(text: string, label: string): { value?: number; error?: string } {
	const trimmed = text.trim();
	if (trimmed === '') return {};
	const n = Number(trimmed);
	if (!Number.isFinite(n)) return { error: `${label} must be a finite number.` };
	return { value: n };
}

/**
 * Turn the editor's slot rows into the template's `slots` object. Valid rows are kept (so the live preview can
 * still resolve bindings while the author fixes another row); every refusal is listed in `errors`.
 */
export function buildSlots(drafts: SlotDraft[]): {
	slots: Record<string, SurfaceSlot>;
	errors: string[];
} {
	const slots: Record<string, SurfaceSlot> = {};
	const errors: string[] = [];
	const seen = new Set<string>();
	if (drafts.length > MAX_SLOTS) errors.push(`A template declares at most ${MAX_SLOTS} slots.`);
	for (const draft of drafts) {
		const name = draft.name.trim();
		const rowErrors: string[] = [];
		let nameOk = true;
		if (!validSlotName(name)) {
			nameOk = false;
			rowErrors.push(
				`slot ${name}: a slot name starts with a lower-case letter and uses up to 32 lower-case letters, digits or underscores`,
			);
		} else if (seen.has(name)) {
			nameOk = false;
			rowErrors.push(`slot ${name}: the slot is declared twice`);
		} else {
			seen.add(name);
		}
		const slot: SurfaceSlot = { type: draft.type, required: draft.required };
		if (draft.type === 'integer' || draft.type === 'number') {
			const min = parseNumberField(draft.min, 'min');
			if (min.error) rowErrors.push(`slot ${name}: ${min.error}`);
			else if (min.value !== undefined) slot.min = min.value;
			const max = parseNumberField(draft.max, 'max');
			if (max.error) rowErrors.push(`slot ${name}: ${max.error}`);
			else if (max.value !== undefined) slot.max = max.value;
		} else if (draft.type === 'string') {
			const raw = draft.max_length.trim();
			if (raw !== '') {
				const n = Number(raw);
				if (!Number.isInteger(n)) rowErrors.push(`slot ${name}: max_length must be a whole number.`);
				else slot.max_length = n;
			}
		} else if (draft.type === 'enum') {
			slot.values = draft.values
				.split(',')
				.map((value) => value.trim())
				.filter((value) => value !== '');
		}
		if (nameOk) {
			for (const error of validateSlot(slot)) {
				const message = `slot ${name}: ${error}`;
				if (!rowErrors.includes(message)) rowErrors.push(message);
			}
		}
		if (rowErrors.length) {
			for (const error of rowErrors) if (!errors.includes(error)) errors.push(error);
		} else if (nameOk) {
			slots[name] = slot;
		}
	}
	return { slots, errors };
}

/** Parse the components JSON editor; returns the array or a readable error. */
export function parseComponentsJson(text: string): { components?: unknown[]; error?: string } {
	let value: unknown;
	try {
		value = JSON.parse(text);
	} catch (e) {
		return { error: `Components JSON: ${e instanceof Error ? e.message : 'invalid JSON'}.` };
	}
	if (!Array.isArray(value)) return { error: 'Components must be a JSON array of component objects.' };
	return { components: value };
}

export interface BuiltTemplate {
	/** Best-effort template built from the current editor state — used by the live preview even when invalid. */
	draft: SurfaceTemplate;
	/** Present only when the draft passes every client check. */
	template?: SurfaceTemplate;
	/** Every client validation error; empty when the draft is saveable. */
	errors: string[];
	/** The parsed components, or null when the JSON editor does not hold an array. */
	components: unknown[] | null;
	slots: Record<string, SurfaceSlot>;
}

/** Compile the editor's form state into a template payload plus its validation errors. */
export function buildTemplate(
	keyInput: string,
	descriptionInput: string,
	drafts: SlotDraft[],
	componentsText: string,
): BuiltTemplate {
	const errors: string[] = [];
	const { slots, errors: slotErrors } = buildSlots(drafts);
	for (const error of slotErrors) if (!errors.includes(error)) errors.push(error);
	const parsed = parseComponentsJson(componentsText);
	if (parsed.error) errors.push(parsed.error);
	const candidate = normalizeTemplate({
		key: keyInput,
		description: descriptionInput.trim(),
		catalog: SURFACE_CATALOG_ID,
		slots,
		components: parsed.components ?? [],
	});
	if (parsed.error) {
		if (!validKey(candidate.key)) errors.push(KEY_ERROR);
		if (charCount(candidate.description) > MAX_DESCRIPTION_CHARS) errors.push(DESCRIPTION_ERROR);
	} else {
		for (const error of validateTemplate(candidate)) if (!errors.includes(error)) errors.push(error);
	}
	const built: BuiltTemplate = {
		draft: candidate,
		errors,
		components: parsed.components ?? null,
		slots,
	};
	if (errors.length === 0) built.template = candidate;
	return built;
}

// ---- sample slot values ---------------------------------------------------------------------------------------------

const stringSample = (name: string, maxLength: number): string => {
	const n = name.toLowerCase();
	let sample = 'Sample text';
	if (n.includes('email')) sample = 'visitor@example.com';
	else if (n.includes('company')) sample = 'Acme Ltd';
	else if (n.includes('phone')) sample = '+31 20 000 0000';
	else if (n.includes('name')) sample = 'Alex Sample';
	else if (n.includes('message')) sample = 'I would like to know more.';
	return Array.from(sample).slice(0, Math.max(0, maxLength)).join('');
};

/** One plausible sample value for a slot, used to resolve `@path` bindings in the preview. */
export function sampleForSlot(name: string, slot: SurfaceSlot): unknown {
	switch (slot.type) {
		case 'boolean':
			return true;
		case 'enum':
			return slot.values?.[0] ?? '';
		case 'integer': {
			const lo = slot.min != null ? Math.ceil(slot.min) : null;
			const hi = slot.max != null ? Math.floor(slot.max) : null;
			let value = lo ?? 1;
			if (hi != null && value > hi) value = hi;
			return value;
		}
		case 'number': {
			const value = slot.min ?? 1;
			return slot.max != null && value > slot.max ? slot.max : value;
		}
		case 'string':
			return stringSample(name, slot.max_length ?? MAX_STRING_SLOT_CHARS);
	}
}

/** Sample data for every declared slot, keyed by slot name. */
export function sampleData(slots: Record<string, SurfaceSlot>): Record<string, unknown> {
	const data: Record<string, unknown> = {};
	for (const [name, slot] of Object.entries(slots)) data[name] = sampleForSlot(name, slot);
	return data;
}

// ---- data model resolution + component indexing --------------------------------------------------------------------

/** Resolve a JSON pointer (`/slot`, `/a/b`, array index; `~0`/`~1` escapes) against the data model. */
export function pointer(path: unknown, model: unknown): unknown {
	if (typeof path !== 'string') return undefined;
	if (path === '' || path === '/') return model;
	if (path.charAt(0) !== '/') return undefined;
	const parts = path.slice(1).split('/');
	let current: unknown = model;
	for (const raw of parts) {
		const key = raw.replace(/~1/g, '/').replace(/~0/g, '~');
		if (current == null) return undefined;
		if (Array.isArray(current)) {
			const idx = Number(key);
			if (!Number.isFinite(idx) || idx < 0) return undefined;
			current = current[idx];
		} else if (typeof current === 'object') {
			const object = current as JsonObject;
			if (!Object.prototype.hasOwnProperty.call(object, key)) return undefined;
			current = object[key];
		} else {
			return undefined;
		}
	}
	return current;
}

/** A DynamicValue: `{"@path": "/slot"}` resolves against the data model; a function call is refused; literals pass. */
export function resolveValue(value: unknown, model: unknown): unknown {
	if (isObject(value)) {
		if (typeof value['@path'] === 'string') return pointer(value['@path'], model);
		if (typeof value['@call'] === 'string') return undefined;
	}
	return value;
}

/** A DynamicString/DynamicNumber/... as displayed text; null/undefined/objects render as `''`. */
export function textOf(value: unknown, model: unknown): string {
	const resolved = resolveValue(value, model);
	if (resolved == null) return '';
	if (typeof resolved === 'string') return resolved;
	if (typeof resolved === 'number' || typeof resolved === 'boolean') return String(resolved);
	return '';
}

/** Reserved keys never reach an object through a `@path` binding from untrusted envelope JSON. */
function safePathKey(key: string): boolean {
	return key !== '__proto__' && key !== 'constructor' && key !== 'prototype';
}

/** Set a value at a JSON pointer, creating intermediate objects (used by preview inputs). */
export function setPointer(model: JsonObject, path: string, value: unknown): void {
	if (typeof path !== 'string' || path.charAt(0) !== '/') return;
	const parts = path.slice(1).split('/');
	let current: unknown = model;
	for (let i = 0; i < parts.length - 1; i++) {
		const key = parts[i]!.replace(/~1/g, '/').replace(/~0/g, '~');
		if (!safePathKey(key)) return;
		if (!isObject(current) && !Array.isArray(current)) return;
		const container = current as JsonObject;
		if (!isObject(container[key]) && !Array.isArray(container[key])) container[key] = {};
		current = container[key];
	}
	const last = parts[parts.length - 1]!.replace(/~1/g, '/').replace(/~0/g, '~');
	if (!safePathKey(last)) return;
	if (isObject(current)) current[last] = value;
}

/** Only an http(s) URL is rendered in an Image; anything else (javascript:, data:, …) is omitted. */
export function safeUrl(value: unknown): string {
	if (typeof value !== 'string') return '';
	return /^https?:\/\//i.test(value) ? value : '';
}

export interface IndexedComponents {
	components: Record<string, JsonObject>;
	root: string | null;
}

/** Index components from an array of `{id, component, …}` objects or an id-keyed map. */
export function indexComponents(raw: unknown): IndexedComponents {
	const components: Record<string, JsonObject> = {};
	let root: string | null = null;
	const safeId = (id: string) => id !== '__proto__' && id !== 'constructor' && id !== 'prototype';
	if (Array.isArray(raw)) {
		for (const item of raw) {
			if (isObject(item) && typeof item.id === 'string' && item.id && safeId(item.id)) {
				components[item.id] = item;
				if (item.id === 'root') root = 'root';
			}
		}
	} else if (isObject(raw)) {
		for (const [key, item] of Object.entries(raw)) {
			if (!isObject(item) || !safeId(key)) continue;
			const copy: JsonObject = { ...item };
			if (!copy.id) copy.id = key;
			components[key] = copy;
			if (key === 'root') root = 'root';
		}
	}
	if (!root && Object.prototype.hasOwnProperty.call(components, 'root')) root = 'root';
	if (!root) root = Object.keys(components)[0] ?? null;
	return { components, root };
}

/** The static child ids of a component's `child` or `children` (template-list objects are ignored here). */
export function childrenOf(component: JsonObject): string[] {
	const children = component.children;
	if (Array.isArray(children)) return children.filter((c): c is string => typeof c === 'string');
	if (isObject(children) && typeof children.componentId === 'string') return [children.componentId];
	return [];
}

/** A deep copy of a template (for loading an example into the editor without sharing state). */
export function cloneTemplate(template: SurfaceTemplate): SurfaceTemplate {
	return JSON.parse(JSON.stringify(template)) as SurfaceTemplate;
}

// ---- shipped examples -----------------------------------------------------------------------------------------------

/** The contact_card template the website assistant uses: name, email and company with a contact_request button. */
export const CONTACT_CARD_TEMPLATE: SurfaceTemplate = {
	key: 'contact_card',
	description: 'Ask the visitor to share their name, email and company so the team can follow up.',
	catalog: SURFACE_CATALOG_ID,
	slots: {
		name: { type: 'string', required: true, max_length: 80 },
		email: { type: 'string', required: true, max_length: 200 },
		company: { type: 'string', required: false, max_length: 120 },
	},
	components: [
		{ id: 'root', component: 'Card', child: 'column' },
		{
			id: 'column',
			component: 'Column',
			children: ['title', 'name', 'email', 'company', 'submit'],
		},
		{ id: 'title', component: 'Text', text: 'Talk to our team' },
		{ id: 'name', component: 'Text', text: { '@path': '/name' } },
		{ id: 'email', component: 'Text', text: { '@path': '/email' }, variant: 'caption' },
		{ id: 'company', component: 'Text', text: { '@path': '/company' }, variant: 'caption' },
		{
			id: 'submit',
			component: 'Button',
			variant: 'primary',
			child: 'submit_label',
			action: {
				event: {
					name: 'contact_request',
					context: {
						name: { '@path': '/name' },
						email: { '@path': '/email' },
						company: { '@path': '/company' },
					},
				},
			},
		},
		{ id: 'submit_label', component: 'Text', text: 'Send my details' },
	],
};

/** A booking form example exercising the form-capable Basic Catalog components. */
export const BOOKING_FORM_TEMPLATE: SurfaceTemplate = {
	key: 'booking_form',
	description: 'Collect a call topic, seat count, message and update opt-in, then dispatch booking_request.',
	catalog: SURFACE_CATALOG_ID,
	slots: {
		topic: { type: 'enum', required: true, values: ['sales', 'support'] },
		seats: { type: 'integer', required: true, min: 1, max: 50 },
		newsletter: { type: 'boolean' },
		message: { type: 'string', max_length: 200 },
	},
	components: [
		{ id: 'root', component: 'Column', children: ['card', 'divider', 'footer'] },
		{ id: 'card', component: 'Card', child: 'form' },
		{
			id: 'form',
			component: 'Column',
			children: ['title', 'intro', 'topic', 'seats', 'newsletter', 'message', 'submit'],
		},
		{ id: 'title', component: 'Text', text: 'Book a call' },
		{
			id: 'intro',
			component: 'Text',
			text: 'Tell us what you need and we will reply by email.',
			variant: 'caption',
		},
		{
			id: 'topic',
			component: 'ChoicePicker',
			label: 'Topic',
			variant: 'mutuallyExclusive',
			options: [
				{ label: 'Sales', value: 'sales' },
				{ label: 'Support', value: 'support' },
			],
			value: { '@path': '/topic' },
		},
		{
			id: 'seats',
			component: 'Slider',
			label: 'Seats',
			min: 1,
			max: 50,
			steps: 49,
			value: { '@path': '/seats' },
		},
		{
			id: 'newsletter',
			component: 'CheckBox',
			label: 'Send me product updates',
			value: { '@path': '/newsletter' },
		},
		{
			id: 'message',
			component: 'TextField',
			label: 'Message',
			placeholder: 'How can we help?',
			variant: 'longText',
			value: { '@path': '/message' },
		},
		{
			id: 'submit',
			component: 'Button',
			variant: 'primary',
			child: 'submit_label',
			action: {
				event: {
					name: 'booking_request',
					context: {
						topic: { '@path': '/topic' },
						seats: { '@path': '/seats' },
						newsletter: { '@path': '/newsletter' },
						message: { '@path': '/message' },
					},
				},
			},
		},
		{ id: 'submit_label', component: 'Text', text: 'Send request' },
		{ id: 'divider', component: 'Divider' },
		{ id: 'footer', component: 'Row', children: ['icon', 'hint'] },
		{ id: 'icon', component: 'Icon', name: 'calendarToday' },
		{
			id: 'hint',
			component: 'Text',
			text: 'We usually respond within one business day.',
			variant: 'caption',
		},
	],
};

export const EXAMPLE_TEMPLATES: readonly SurfaceTemplate[] = [CONTACT_CARD_TEMPLATE, BOOKING_FORM_TEMPLATE];

/** A minimal starting template for "New template": one root Column with a Text child. */
export function blankTemplate(): SurfaceTemplate {
	return {
		key: '',
		description: '',
		catalog: SURFACE_CATALOG_ID,
		slots: {},
		components: [
			{ id: 'root', component: 'Column', children: ['title'] },
			{ id: 'title', component: 'Text', text: 'Hello from the assistant' },
		],
	};
}

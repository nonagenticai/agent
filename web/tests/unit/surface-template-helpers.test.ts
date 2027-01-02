// Pure helpers behind J27 Surface templates: client validation mirroring the server's
// `interaction/surface_template.rs`, the form → payload compiler, sample slot values, and data-model resolution.
import { describe, expect, it } from 'vitest';
import {
	BOOKING_FORM_TEMPLATE,
	CONTACT_CARD_TEMPLATE,
	EXAMPLE_TEMPLATES,
	MAX_DESCRIPTION_CHARS,
	MAX_SLOTS,
	SURFACE_CATALOG_ID,
	buildSlots,
	buildTemplate,
	cloneTemplate,
	emptySlotDraft,
	normalizeTemplate,
	parseComponentsJson,
	pointer,
	resolveValue,
	safeUrl,
	sampleData,
	slotsToDrafts,
	textOf,
	validKey,
	validSlotName,
	validateTemplate,
} from '../../src/lib/surfaces/template';
import type { SurfaceSlot, SurfaceTemplate } from '../../src/lib/api/types/interaction';

const template = (over: Partial<SurfaceTemplate> = {}): SurfaceTemplate => ({
	key: 'sample_card',
	description: '',
	catalog: SURFACE_CATALOG_ID,
	slots: {},
	components: [{ id: 'root', component: 'Text', text: 'Hello' }],
	...over,
});

describe('surface template keys and slot names', () => {
	it('matches the server regex and length limits', () => {
		expect(validKey('contact_card')).toBe(true);
		expect(validKey('a')).toBe(true);
		expect(validKey('a' + 'b'.repeat(63))).toBe(true);
		expect(validKey('a' + 'b'.repeat(64))).toBe(false);
		expect(validKey('Contact')).toBe(false);
		expect(validKey('contact-card')).toBe(false);
		expect(validKey('1card')).toBe(false);

		expect(validSlotName('email')).toBe(true);
		expect(validSlotName('a' + 'b'.repeat(31))).toBe(true);
		expect(validSlotName('a' + 'b'.repeat(32))).toBe(false);
		expect(validSlotName('Email')).toBe(false);
		expect(validSlotName('e-mail')).toBe(false);
	});
});

describe('validateTemplate mirrors the server validator', () => {
	it('accepts the shipped examples', () => {
		expect(EXAMPLE_TEMPLATES.map((t) => t.key)).toEqual(['contact_card', 'booking_form']);
		for (const example of EXAMPLE_TEMPLATES) expect(validateTemplate(example), example.key).toEqual([]);
		expect(CONTACT_CARD_TEMPLATE.slots.name).toMatchObject({ type: 'string', required: true });
		expect(BOOKING_FORM_TEMPLATE.slots.topic).toMatchObject({ type: 'enum', values: ['sales', 'support'] });
	});

	it('refuses a bad key, long description and foreign catalog', () => {
		const errors = validateTemplate(
			template({
				key: 'Bad-Key',
				description: 'x'.repeat(MAX_DESCRIPTION_CHARS + 1),
				catalog: 'https://example.com/other.json',
			}),
		);
		expect(errors.some((e) => e.includes('template key'))).toBe(true);
		expect(errors.some((e) => e.includes('description is at most 200'))).toBe(true);
		expect(errors.some((e) => e.includes('Basic Catalog'))).toBe(true);
	});

	it('checks slot rules: bounds, enum values and type-specific fields', () => {
		const slots: Record<string, SurfaceSlot> = {
			seats: { type: 'integer', min: 1.5, max: 2 },
			count: { type: 'integer', min: 5, max: 2 },
			plan: { type: 'enum', values: ['basic', 'basic'] },
			email: { type: 'string', max_length: 201 },
			flag: { type: 'boolean', min: 0 },
		};
		const errors = validateTemplate(template({ slots }));
		expect(errors).toContain(
			'slot seats: a slot bound must be a whole number: the stored template stores bounds as integers only',
		);
		expect(errors).toContain('slot count: min is above max');
		expect(errors).toContain('slot plan: the enum value "basic" is declared twice');
		expect(errors).toContain("slot email: a string slot's max_length is 1..=200");
		expect(errors).toContain('slot flag: a boolean slot declares no bounds or values');
		const many: Record<string, SurfaceSlot> = {};
		for (let i = 0; i < MAX_SLOTS + 1; i++) many[`s${i}`] = { type: 'string' };
		expect(validateTemplate(template({ slots: many }))).toContain('A template declares at most 16 slots.');
	});

	it('refuses undeclared bindings, URL bindings, @call and malformed components', () => {
		expect(
			validateTemplate(
				template({ components: [{ id: 'root', component: 'Text', text: { '@path': '/missing' } }] }),
			),
		).toContain('component root: text binds /missing, which is not a declared slot');

		expect(
			validateTemplate(
				template({
					slots: { photo: { type: 'string' } },
					components: [{ id: 'root', component: 'Image', url: { '@path': '/photo' } }],
				}),
			),
		).toContain('component root: url is a literal; a slot cannot put a URL in front of the visitor (/photo)');

		expect(
			validateTemplate(
				template({
					components: [{ id: 'root', component: 'Text', text: { '@call': 'formatString' } }],
				}),
			),
		).toContain('component root: text calls a function; a v1 template binds a slot only');

		const errors = validateTemplate(
			template({
				components: [
					{ id: 'root', component: 'Column', children: ['title'] },
					{ id: 'title', component: 'Text', text: 'Hi', variant: 'title', extra: true },
					{ id: 'bad', component: 'Nope' },
				],
			}),
		);
		expect(errors).toContain('component title: Text has no property extra');
		expect(errors).toContain('component title: variant must be one of caption, body');
		expect(errors).toContain('component bad: Nope is not in the Basic Catalog');
	});

	it('validates the component graph: one root, reachable, acyclic, action events named', () => {
		expect(
			validateTemplate(template({ components: [{ id: 'title', component: 'Text', text: 'Hi' }] })),
		).toContain('A template has one component with id "root".');

		expect(
			validateTemplate(
				template({
					components: [
						{ id: 'root', component: 'Column', children: ['title'] },
						{ id: 'title', component: 'Text', text: 'Hi' },
						{ id: 'orphan', component: 'Text', text: 'Lost' },
					],
				}),
			),
		).toContain('every component is reachable from root; unreachable: orphan');

		expect(
			validateTemplate(
				template({
					components: [
						{ id: 'root', component: 'Column', children: ['a'] },
						{ id: 'a', component: 'Column', children: ['b'] },
						{ id: 'b', component: 'Column', children: ['a'] },
					],
				}),
			),
		).toContain('component b: child a makes a cycle');

		expect(
			validateTemplate(
				template({
					components: [
						{ id: 'root', component: 'Button', child: 'label', action: { event: {} } },
						{ id: 'label', component: 'Text', text: 'Go' },
					],
				}),
			),
		).toContain('component root: action.event requires a non-empty name');
	});
});

describe('the editor form compiles to a template payload', () => {
	it('builds slots from rows and reports bad rows without dropping the valid ones', () => {
		const drafts = [
			{ ...emptySlotDraft(), name: 'seats', type: 'integer' as const, required: true, min: '1', max: '50' },
			{ ...emptySlotDraft(), name: 'plan', type: 'enum' as const, values: 'basic, pro' },
			{ ...emptySlotDraft(), name: 'email', type: 'string' as const, max_length: '80' },
			{ ...emptySlotDraft(), name: 'Bad Name', type: 'string' as const },
			{ ...emptySlotDraft(), name: 'seats', type: 'integer' as const },
			{ ...emptySlotDraft(), name: 'ratio', type: 'number' as const, min: 'oops' },
		];
		const { slots, errors } = buildSlots(drafts);
		expect(Object.keys(slots).sort()).toEqual(['email', 'plan', 'seats']);
		expect(slots.seats).toEqual({ type: 'integer', required: true, min: 1, max: 50 });
		expect(slots.plan).toEqual({ type: 'enum', required: false, values: ['basic', 'pro'] });
		expect(slots.email).toEqual({ type: 'string', required: false, max_length: 80 });
		expect(errors.some((e) => e.includes('Bad Name'))).toBe(true);
		expect(errors).toContain('slot seats: the slot is declared twice');
		expect(errors).toContain('slot ratio: min must be a finite number.');
	});

	it('round-trips the contact_card example through the form state', () => {
		const drafts = slotsToDrafts(CONTACT_CARD_TEMPLATE.slots);
		const text = JSON.stringify(CONTACT_CARD_TEMPLATE.components, null, 2);
		const built = buildTemplate(' contact_card ', CONTACT_CARD_TEMPLATE.description, drafts, text);
		expect(built.errors).toEqual([]);
		expect(built.template).toEqual(CONTACT_CARD_TEMPLATE);
	});

	it('keeps a best-effort draft for the preview and no template when invalid', () => {
		const drafts = [{ ...emptySlotDraft(), name: 'email', type: 'string' as const }];
		const built = buildTemplate(
			'Bad-Key',
			'x',
			drafts,
			JSON.stringify([{ id: 'root', component: 'Text', text: { '@path': '/email' } }]),
		);
		expect(built.template).toBeUndefined();
		expect(built.errors).toContain(
			'A template key starts with a lower-case letter and uses up to 64 lower-case letters, digits or underscores.',
		);
		expect(built.draft.key).toBe('Bad-Key');
		expect(built.slots.email).toBeTruthy();
		expect(built.components).toHaveLength(1);

		const badJson = buildTemplate('contact_card', '', [], '[{');
		expect(badJson.template).toBeUndefined();
		expect(badJson.components).toBeNull();
		expect(badJson.errors.some((e) => e.startsWith('Components JSON:'))).toBe(true);

		expect(parseComponentsJson('{"not":"an array"}').error).toBe(
			'Components must be a JSON array of component objects.',
		);
	});

	it('normalizes template defaults', () => {
		expect(normalizeTemplate({ key: ' card ', components: [] })).toEqual({
			key: 'card',
			description: '',
			catalog: SURFACE_CATALOG_ID,
			slots: {},
			components: [],
		});
		expect(cloneTemplate(CONTACT_CARD_TEMPLATE)).toEqual(CONTACT_CARD_TEMPLATE);
		expect(cloneTemplate(CONTACT_CARD_TEMPLATE)).not.toBe(CONTACT_CARD_TEMPLATE);
	});
});

describe('sample values and data-model resolution', () => {
	it('generates a plausible value per slot type', () => {
		const slots: Record<string, SurfaceSlot> = {
			email: { type: 'string', max_length: 10 },
			seats: { type: 'integer', min: 2, max: 5 },
			ratio: { type: 'number', min: 0.5, max: 2 },
			plan: { type: 'enum', values: ['basic', 'pro'] },
			ok: { type: 'boolean' },
			other: { type: 'string' },
		};
		const data = sampleData(slots);
		expect(String(data.email)).toHaveLength(10);
		expect(data.seats).toBe(2);
		expect(data.ratio).toBe(0.5);
		expect(data.plan).toBe('basic');
		expect(data.ok).toBe(true);
		expect(data.other).toBe('Sample text');
	});

	it('resolves JSON pointers, bindings, display text and safe URLs', () => {
		expect(pointer('/name', { name: 'Alex' })).toBe('Alex');
		expect(pointer('/a/b', { a: { b: 2 } })).toBe(2);
		expect(pointer('/a~1b', { 'a/b': 'slash' })).toBe('slash');
		expect(pointer('/list/1', { list: ['x', 'y'] })).toBe('y');
		expect(pointer('/missing', {})).toBeUndefined();
		expect(pointer('', { a: 1 })).toEqual({ a: 1 });

		expect(resolveValue({ '@path': '/email' }, { email: 'a@b.c' })).toBe('a@b.c');
		expect(resolveValue({ '@call': 'formatString' }, {})).toBeUndefined();
		expect(resolveValue('literal', {})).toBe('literal');

		expect(textOf({ '@path': '/n' }, { n: 3 })).toBe('3');
		expect(textOf({ '@path': '/missing' }, {})).toBe('');
		expect(textOf({ '@path': '/obj' }, { obj: { x: 1 } })).toBe('');

		expect(safeUrl('https://example.com/a.png')).toBe('https://example.com/a.png');
		expect(safeUrl('http://example.com/a.png')).toBe('http://example.com/a.png');
		expect(safeUrl('javascript:alert(1)')).toBe('');
		expect(safeUrl('data:text/html,hi')).toBe('');
	});
});

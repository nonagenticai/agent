// The public webchat widget's A2UI 1.0 surface renderer
// (crates/agent-api/src/channels/webchat_surface.js): envelope state, @path resolution, DOM rendering and
// button action resolution. jsdom environment, same harness as webchat-markdown.test.ts.
import { describe, expect, it } from 'vitest';

await import('../../../crates/agent-api/src/channels/webchat_surface.js');

type Surface = { components: Record<string, any>; dataModel: Record<string, any>; root: string | null };
type Action = {
	surfaceId: string;
	name: string;
	sourceComponentId?: string;
	context: Record<string, unknown>;
};

const SURF = (
	globalThis as unknown as {
		NonAgenticWebchatSurface: {
			applyEnvelopes(surfaces: Record<string, Surface>, envelopes: unknown[]): boolean;
			render(
				doc: Document,
				container: Element,
				surfaceId: string,
				surface: Surface,
				opts: { onAction?: (a: Action) => void; onDataChange?: (id: string) => void },
			): Element;
			resolve(v: unknown, model: Record<string, unknown>): unknown;
			pointer(path: string, model: unknown): unknown;
		};
	}
).NonAgenticWebchatSurface;

function envelope(surfaceId = 'contact_card', dataModel: Record<string, unknown> = {}) {
	return [
		{
			version: '1.0',
			createSurface: {
				surfaceId,
				catalogId: 'https://a2ui.org/specification/v1_0/catalogs/basic/catalog.json',
				components: [
					{ id: 'root', component: 'Card', child: 'col' },
					{ id: 'col', component: 'Column', children: ['title', 'name', 'email', 'cta'] },
					{ id: 'title', component: 'Text', text: 'Talk to us' },
					{ id: 'name', component: 'Text', text: { '@path': '/name' } },
					{ id: 'email', component: 'Text', text: { '@path': '/email' } },
					{
						id: 'cta',
						component: 'Button',
						variant: 'primary',
						child: 'btn',
						action: {
							event: {
								name: 'contact_request',
								context: { name: { '@path': '/name' }, email: { '@path': '/email' }, kind: 'card' },
							},
						},
					},
					{ id: 'btn', component: 'Text', text: 'Contact us' },
				],
				dataModel,
			},
		},
	];
}

describe('webchat widget A2UI surfaces', () => {
	it('applies createSurface, updateComponents, updateDataModel and deleteSurface', () => {
		const surfaces: Record<string, Surface> = {};
		expect(SURF.applyEnvelopes(surfaces, envelope())).toBe(true);
		expect(Object.keys(surfaces)).toEqual(['contact_card']);
		expect(surfaces.contact_card!.root).toBe('root');

		// updateComponents merges a component by id (and adds a new one)
		expect(
			SURF.applyEnvelopes(surfaces, [
				{
					updateComponents: {
						surfaceId: 'contact_card',
						components: [{ id: 'title', component: 'Text', text: 'Changed' }],
					},
				},
			]),
		).toBe(true);
		expect(surfaces.contact_card!.components.title.text).toBe('Changed');

		// updateDataModel A2UI 1.0 form {path, value} and the server form {data}
		SURF.applyEnvelopes(surfaces, [
			{ updateDataModel: { surfaceId: 'contact_card', path: '/name', value: 'Ada' } },
		]);
		SURF.applyEnvelopes(surfaces, [
			{ updateDataModel: { surfaceId: 'contact_card', data: { email: 'ada@example.com' } } },
		]);
		expect(surfaces.contact_card!.dataModel).toEqual({ name: 'Ada', email: 'ada@example.com' });

		expect(SURF.applyEnvelopes(surfaces, [{ deleteSurface: { surfaceId: 'contact_card' } }])).toBe(true);
		expect(surfaces.contact_card).toBeUndefined();

		// a patch without a base is ignored (not created)
		expect(
			SURF.applyEnvelopes(surfaces, [
				{
					updateComponents: {
						surfaceId: 'missing',
						components: [{ id: 'root', component: 'Text', text: 'x' }],
					},
				},
			]),
		).toBe(false);
		expect(surfaces.missing).toBeUndefined();
	});

	it('resolves @path pointers against the data model', () => {
		expect(SURF.resolve({ '@path': '/name' }, { name: 'Ada' })).toBe('Ada');
		expect(SURF.resolve({ '@path': '/a/b' }, { a: { b: 2 } })).toBe(2);
		expect(SURF.resolve({ '@path': '/list/1' }, { list: ['x', 'y'] })).toBe('y');
		expect(SURF.resolve({ '@path': '/a~1b' }, { 'a/b': 'slash' })).toBe('slash');
		expect(SURF.resolve({ '@call': 'openUrl' }, {})).toBeUndefined();
		expect(SURF.resolve('literal', {})).toBe('literal');
	});

	it('renders a card as DOM nodes with textContent only and resolves button context', () => {
		const box = document.createElement('div');
		let got: Action | null = null;
		SURF.render(
			document,
			box,
			'contact_card',
			{
				components: {},
				dataModel: {},
				root: null,
			},
			{},
		);
		const surfaces: Record<string, Surface> = {};
		SURF.applyEnvelopes(
			surfaces,
			envelope('contact_card', { name: 'Ada <b>Lovelace</b>', email: 'ada@example.com' }),
		);
		SURF.render(document, box, 'contact_card', surfaces.contact_card!, {
			onAction: (a) => {
				got = a;
			},
		});
		const card = box.querySelector('.a2ui-card');
		expect(card).not.toBeNull();
		expect(box.querySelectorAll('.a2ui-text').length).toBeGreaterThanOrEqual(3);
		// literal markup stays text, never parsed as HTML
		const texts = Array.from(box.querySelectorAll('.a2ui-text')).map((n) => n.textContent);
		expect(texts).toContain('Ada <b>Lovelace</b>');
		expect(box.querySelector('b')).toBeNull();
		const button = box.querySelector('button.a2ui-btn') as HTMLButtonElement;
		expect(button).not.toBeNull();
		expect(button.getAttribute('type')).toBe('button');
		expect(button.textContent).toBe('Contact us');
		button.click();
		expect(got).not.toBeNull();
		expect(got!.surfaceId).toBe('contact_card');
		expect(got!.name).toBe('contact_request');
		expect(got!.sourceComponentId).toBe('cta');
		expect(got!.context).toEqual({ name: 'Ada <b>Lovelace</b>', email: 'ada@example.com', kind: 'card' });
	});

	it('renders input components and writes their value back into the data model for later actions', () => {
		const surfaces: Record<string, Surface> = {};
		SURF.applyEnvelopes(surfaces, [
			{
				createSurface: {
					surfaceId: 'form',
					components: [
						{ id: 'root', component: 'Column', children: ['name', 'ok', 'send'] },
						{ id: 'name', component: 'TextField', label: 'Name', value: { '@path': '/name' } },
						{ id: 'ok', component: 'CheckBox', label: 'Consent', value: { '@path': '/consent' } },
						{
							id: 'send',
							component: 'Button',
							child: 'sendlabel',
							action: {
								event: {
									name: 'submit',
									context: { name: { '@path': '/name' }, consent: { '@path': '/consent' } },
								},
							},
						},
						{ id: 'sendlabel', component: 'Text', text: 'Send' },
					],
					dataModel: { name: '', consent: false },
				},
			},
		]);
		const box = document.createElement('div');
		let got: Action | null = null;
		SURF.render(document, box, 'form', surfaces.form!, {
			onAction: (a) => (got = a),
		});
		const input = box.querySelector('input.a2ui-input') as HTMLInputElement;
		input.value = 'Ada';
		input.dispatchEvent(new Event('input'));
		const cb = box.querySelector('input[type="checkbox"]') as HTMLInputElement;
		cb.checked = true;
		cb.dispatchEvent(new Event('change'));
		(box.querySelector('button.a2ui-btn') as HTMLButtonElement).click();
		expect(got).not.toBeNull();
		expect(got!.context).toEqual({ name: 'Ada', consent: true });
	});

	it('drops unsafe image URLs and unknown components', () => {
		const surfaces: Record<string, Surface> = {};
		SURF.applyEnvelopes(surfaces, [
			{
				createSurface: {
					surfaceId: 'x',
					components: [
						{ id: 'root', component: 'Column', children: ['bad', 'unknown'] },
						{ id: 'bad', component: 'Image', url: 'javascript:alert(1)', description: 'x' },
						{ id: 'unknown', component: 'Chart' },
					],
					dataModel: {},
				},
			},
		]);
		const box = document.createElement('div');
		SURF.render(document, box, 'x', surfaces.x!, {});
		expect(box.querySelector('img')).toBeNull();
		expect(box.querySelector('.a2ui-card')).toBeNull();
	});
});

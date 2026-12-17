// The console preview renderer (web/src/lib/surfaces/render.ts): the Basic Catalog subset the public widget
// draws, as DOM nodes only, with @path bindings resolved against the data model and literal http(s) URLs.
import { describe, expect, it, vi } from 'vitest';
import { renderSurface, type SurfaceAction } from '../../src/lib/surfaces/render';

function mount(
	components: unknown[],
	data: Record<string, unknown> = {},
	opts: { onAction?: (a: SurfaceAction) => void; onDataChange?: (surfaceId: string) => void } = {},
): HTMLElement {
	const container = document.createElement('div');
	renderSurface(document, container, 'preview', components, data, opts);
	return container;
}

const formComponents = [
	{
		id: 'root',
		component: 'Column',
		children: ['row', 'list', 'text', 'divider', 'field', 'check', 'choice', 'slider', 'tabs', 'icon'],
	},
	{ id: 'row', component: 'Row', children: ['row_text'] },
	{ id: 'row_text', component: 'Text', text: 'row text' },
	{ id: 'list', component: 'List', direction: 'horizontal', children: ['item1', 'item2'] },
	{ id: 'item1', component: 'Text', text: 'one' },
	{ id: 'item2', component: 'Text', text: 'two' },
	{ id: 'text', component: 'Text', text: 'plain text' },
	{ id: 'divider', component: 'Divider' },
	{
		id: 'field',
		component: 'TextField',
		label: 'Email',
		value: { '@path': '/email' },
		placeholder: 'you@example.com',
	},
	{ id: 'check', component: 'CheckBox', label: 'Updates', value: { '@path': '/updates' } },
	{
		id: 'choice',
		component: 'ChoicePicker',
		label: 'Topic',
		variant: 'mutuallyExclusive',
		options: [
			{ label: 'Sales', value: 'sales' },
			{ label: 'Support', value: 'support' },
		],
		value: { '@path': '/topic' },
	},
	{ id: 'slider', component: 'Slider', label: 'Seats', min: 1, max: 10, value: { '@path': '/seats' } },
	{
		id: 'tabs',
		component: 'Tabs',
		tabs: [
			{ title: 'First', child: 'tab1' },
			{ title: 'Second', child: 'tab2' },
		],
	},
	{ id: 'tab1', component: 'Text', text: 'tab one' },
	{ id: 'tab2', component: 'Text', text: 'tab two' },
	{ id: 'icon', component: 'Icon', name: 'mail' },
];

describe('console surface preview renderer', () => {
	it('renders Card/Column/Text with @path bindings and never parses HTML', () => {
		const container = mount(
			[
				{ id: 'root', component: 'Card', child: 'col' },
				{ id: 'col', component: 'Column', children: ['title', 'name'] },
				{ id: 'title', component: 'Text', text: 'Hello <b>world</b>' },
				{ id: 'name', component: 'Text', text: { '@path': '/name' }, variant: 'caption' },
			],
			{ name: '<img src=x onerror=alert(1)>' },
		);
		expect(container.querySelector('.a2ui-surface')?.getAttribute('data-surface-id')).toBe('preview');
		expect(container.querySelector('.a2ui-card .a2ui-col')).toBeTruthy();
		const texts = [...container.querySelectorAll('.a2ui-text')].map((n) => n.textContent);
		expect(texts).toEqual(['Hello <b>world</b>', '<img src=x onerror=alert(1)>']);
		expect(container.querySelector('b')).toBeNull();
		expect(container.querySelector('img')).toBeNull();
	});

	it('resolves a Button action context and calls onAction with the source component', () => {
		const onAction = vi.fn();
		const container = mount(
			[
				{ id: 'root', component: 'Column', children: ['submit'] },
				{
					id: 'submit',
					component: 'Button',
					variant: 'primary',
					child: 'label',
					action: {
						event: {
							name: 'contact_request',
							userMessage: 'Send it',
							context: { email: { '@path': '/email' }, kind: 'card' },
						},
					},
				},
				{ id: 'label', component: 'Text', text: 'Send' },
			],
			{ email: 'visitor@example.com' },
			{ onAction },
		);
		const button = container.querySelector<HTMLButtonElement>('button.a2ui-btn');
		expect(button).toBeTruthy();
		expect(button!.className).toContain('a2ui-primary');
		expect(button!.textContent).toBe('Send');
		button!.click();
		expect(onAction).toHaveBeenCalledWith({
			surfaceId: 'preview',
			name: 'contact_request',
			sourceComponentId: 'submit',
			context: { email: 'visitor@example.com', kind: 'card' },
			userMessage: 'Send it',
		});
	});

	it('omits an Image whose URL is not literal http(s)', () => {
		const container = mount([
			{ id: 'root', component: 'Column', children: ['good', 'bad'] },
			{ id: 'good', component: 'Image', url: 'https://example.com/a.png', description: 'Logo' },
			{ id: 'bad', component: 'Image', url: 'javascript:alert(1)' },
		]);
		const images = container.querySelectorAll('img');
		expect(images).toHaveLength(1);
		expect(images[0]?.getAttribute('src')).toBe('https://example.com/a.png');
		expect(images[0]?.getAttribute('alt')).toBe('Logo');
	});

	it('renders the form and layout subset with bound values', () => {
		const container = mount(formComponents, {
			email: 'visitor@example.com',
			updates: true,
			topic: 'support',
			seats: 3,
		});
		expect(container.querySelector('.a2ui-row')).toBeTruthy();
		expect(container.querySelectorAll('.a2ui-row')).toHaveLength(2); // Row + horizontal List
		expect(container.querySelector('[role="separator"]')).toBeTruthy();
		expect(container.querySelector('.a2ui-icon')?.textContent).toBe('mail');

		const input = container.querySelector<HTMLInputElement>('input.a2ui-input');
		expect(input?.value).toBe('visitor@example.com');
		expect(input?.getAttribute('placeholder')).toBe('you@example.com');

		const checkbox = container.querySelector<HTMLInputElement>('.a2ui-check input[type="checkbox"]');
		expect(checkbox?.checked).toBe(true);

		const radios = [...container.querySelectorAll<HTMLInputElement>('.a2ui-choice input')];
		expect(radios).toHaveLength(2);
		expect(radios[1]?.checked).toBe(true);

		const slider = container.querySelector<HTMLInputElement>('input.a2ui-slider');
		expect(slider?.value).toBe('3');
		expect(slider?.getAttribute('min')).toBe('1');
		expect(slider?.getAttribute('max')).toBe('10');

		const tabButtons = [...container.querySelectorAll<HTMLButtonElement>('.a2ui-tab')];
		expect(tabButtons.map((b) => b.textContent)).toEqual(['First', 'Second']);
		expect(container.querySelector('.a2ui-tabbody')?.textContent).toBe('tab one');
		tabButtons[1]!.click();
		expect(container.querySelector('.a2ui-tabbody')?.textContent).toBe('tab two');
		expect(tabButtons[1]!.getAttribute('aria-selected')).toBe('true');
	});

	it('writes a bound input back to the data model and notifies onDataChange', () => {
		const onDataChange = vi.fn();
		const data: Record<string, unknown> = { email: 'old@example.com' };
		const container = mount(
			[{ id: 'root', component: 'TextField', label: 'Email', value: { '@path': '/email' } }],
			data,
			{ onDataChange },
		);
		const input = container.querySelector<HTMLInputElement>('input.a2ui-input')!;
		expect(input.value).toBe('old@example.com');
		input.value = 'new@example.com';
		input.dispatchEvent(new Event('input', { bubbles: true }));
		expect(data.email).toBe('new@example.com');
		expect(onDataChange).toHaveBeenCalledWith('preview');
	});

	it('disables a Button with no agent event action', () => {
		const container = mount([
			{ id: 'root', component: 'Button', child: 'label', action: {} },
			{ id: 'label', component: 'Text', text: 'Inert' },
		]);
		expect(container.querySelector<HTMLButtonElement>('button.a2ui-btn')?.disabled).toBe(true);
	});
});

// The Svelte wrapper around the console preview renderer: mounts the imperative DOM renderer in a reactive
// container and passes actions back to the page.
import { cleanup, fireEvent, render, screen } from '@testing-library/svelte';
import { tick } from 'svelte';
import { afterEach, describe, expect, it, vi } from 'vitest';
import SurfacePreview from '../../src/lib/surfaces/SurfacePreview.svelte';

afterEach(cleanup);

const settle = async () => {
	await tick();
	await new Promise((resolve) => setTimeout(resolve, 0));
	await tick();
};

describe('SurfacePreview component', () => {
	it('renders the template components with bound sample values, DOM-safe', async () => {
		const { container } = render(SurfacePreview, {
			components: [
				{ id: 'root', component: 'Card', child: 'col' },
				{ id: 'col', component: 'Column', children: ['title', 'name'] },
				{ id: 'title', component: 'Text', text: 'Hello' },
				{ id: 'name', component: 'Text', text: { '@path': '/name' } },
			],
			data: { name: '<img src=x onerror=alert(1)>' },
		});
		await settle();
		expect(container.querySelector('.a2ui-surface')?.getAttribute('data-surface-id')).toBe('preview');
		expect(container.querySelector('.a2ui-card')).toBeTruthy();
		expect(screen.getByText('Hello')).toBeTruthy();
		expect(screen.getByText('<img src=x onerror=alert(1)>')).toBeTruthy();
		expect(container.querySelector('img')).toBeNull();
	});

	it('passes a clicked Button action to the page', async () => {
		const onAction = vi.fn();
		const { container } = render(SurfacePreview, {
			components: [
				{ id: 'root', component: 'Column', children: ['submit'] },
				{
					id: 'submit',
					component: 'Button',
					child: 'label',
					action: { event: { name: 'contact_request', context: { email: { '@path': '/email' } } } },
				},
				{ id: 'label', component: 'Text', text: 'Send' },
			],
			data: { email: 'visitor@example.com' },
			onAction,
		});
		await settle();
		const button = container.querySelector<HTMLButtonElement>('button.a2ui-btn');
		expect(button).toBeTruthy();
		await fireEvent.click(button!);
		expect(onAction).toHaveBeenCalledWith({
			surfaceId: 'preview',
			name: 'contact_request',
			sourceComponentId: 'submit',
			context: { email: 'visitor@example.com' },
			userMessage: '',
		});
	});
});

// The filterable dropdown: typing narrows the options, an exact match or a click commits, and enumerated text that
// matches nothing is reverted on blur — a control whose value the server validates never holds junk. `allowCustom`
// is the escape hatch for fields whose value is genuinely free-form.
import { afterEach, describe, expect, it, vi } from 'vitest';
import { cleanup, fireEvent, render, screen } from '@testing-library/svelte';
import { tick } from 'svelte';

import Select from '../../src/lib/ui/Select.svelte';

afterEach(cleanup);

const TIMES = ['08:00', '09:00', '10:00', '14:00'];

function open(props: Record<string, unknown> = {}) {
	const onchange = vi.fn();
	render(Select, { options: TIMES, value: '09:00', ariaLabel: 'Time', onchange, ...props });
	const input = screen.getByRole('combobox') as HTMLInputElement;
	return { input, onchange };
}

describe('Select', () => {
	it('shows the selected label and every option before anything is typed', async () => {
		const { input } = open();
		expect(input.value).toBe('09:00');
		await fireEvent.focus(input);
		expect(screen.getAllByRole('option')).toHaveLength(4);
	});

	it('narrows the options to what the user types', async () => {
		const { input } = open();
		await fireEvent.focus(input);
		await fireEvent.input(input, { target: { value: '1' } });
		expect(screen.getAllByRole('option').map((o) => o.textContent?.trim())).toEqual(['10:00', '14:00']);
	});

	it('commits the clicked option', async () => {
		const { input, onchange } = open();
		await fireEvent.focus(input);
		await fireEvent.input(input, { target: { value: '14' } });
		await fireEvent.mouseDown(screen.getByRole('option'));
		expect(onchange).toHaveBeenCalledWith('14:00');
		expect(input.value).toBe('14:00');
	});

	it('commits the active option on Enter', async () => {
		const { input, onchange } = open();
		await fireEvent.focus(input);
		await fireEvent.input(input, { target: { value: '1' } });
		await fireEvent.keyDown(input, { key: 'Enter' });
		expect(onchange).toHaveBeenCalledWith('10:00');
	});

	it('reverts text that matches no option, and says so', async () => {
		const { input, onchange } = open();
		await fireEvent.focus(input);
		await fireEvent.input(input, { target: { value: '99:99' } });
		await fireEvent.blur(input);
		await tick();
		expect(onchange).not.toHaveBeenCalled();
		expect(input.value).toBe('09:00');
		expect(screen.getByRole('status').textContent).toMatch(/No matching option/);
	});

	it('commits free text when the field allows it', async () => {
		const { input, onchange } = open({ allowCustom: true });
		await fireEvent.focus(input);
		await fireEvent.input(input, { target: { value: 'gpt-oss-120b' } });
		await fireEvent.blur(input);
		expect(onchange).toHaveBeenCalledWith('gpt-oss-120b');
	});

	it('keeps the caller value type: a numeric option list commits a number', async () => {
		const onchange = vi.fn();
		render(Select, { options: [1, 2, 3], value: 1, onchange });
		const input = screen.getByRole('combobox') as HTMLInputElement;
		await fireEvent.focus(input);
		await fireEvent.input(input, { target: { value: '2' } });
		await fireEvent.mouseDown(screen.getByRole('option'));
		expect(onchange).toHaveBeenCalledWith(2);
	});
});

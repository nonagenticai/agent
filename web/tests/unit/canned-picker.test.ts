import { cleanup, render } from '@testing-library/svelte';
import { afterEach, describe, expect, it } from 'vitest';
import CannedPicker from '../../src/lib/support/ui/CannedPicker.svelte';

afterEach(cleanup);

describe('CannedPicker', () => {
	it('says a failed read failed, instead of claiming the library is empty', () => {
		const r = render(CannedPicker, { replies: [], error: true, onPick: () => {} });
		expect(r.container.textContent).toContain('Saved replies could not be loaded');
		expect(r.container.textContent).not.toContain('No saved replies yet');
	});

	it('says the library is empty only after a read that succeeded', () => {
		const r = render(CannedPicker, { replies: [], onPick: () => {} });
		expect(r.container.textContent).toContain('No saved replies yet');
		expect(r.container.textContent).not.toContain('could not be loaded');
	});
});

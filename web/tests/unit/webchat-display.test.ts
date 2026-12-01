// Web chat widget suggestions (owner direction: the widget shows the shop's identity and a few opening questions,
// not a blank box). The Rust check_settings test carries the same rules server-side.
import { describe, expect, it } from 'vitest';
import { displayError, WEBCHAT_SUGGESTION_MAX } from '../../src/lib/api/types/conversations';

describe('displayError suggestions', () => {
	it('accepts up to four short questions', () => {
		expect(
			displayError({ suggestions: ['Where is my parcel?', 'How do I return an item?'] }),
		).toBeNull();
	});
	it('refuses too many, empty or overlong questions', () => {
		expect(displayError({ suggestions: Array(WEBCHAT_SUGGESTION_MAX + 1).fill('a') })).toMatch(
			/At most/,
		);
		expect(displayError({ suggestions: ['   '] })).toMatch(/1 to/);
		expect(displayError({ suggestions: ['x'.repeat(81)] })).toMatch(/1 to/);
	});
});

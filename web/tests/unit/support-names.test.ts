// The console and support show a person, never a raw channel id. The API falls back to the customer id as
// `customer_name`, so the helper itself must refuse `wc:`/`tg-` values (live audit 2026-12-01: rows titled wc:e31e5429-…).
import { describe, expect, it } from 'vitest';
import { displayName } from '../../src/lib/support/names';

describe('displayName', () => {
	it('keeps a known name', () => {
		expect(displayName('Emma Clarke', 'web_chat', 'wc:abc')).toBe('Emma Clarke');
	});
	it('never shows a raw web chat id as a name', () => {
		expect(displayName('wc:e31e5429-abcd-4f2a', 'web_chat', 'wc:e31e5429-abcd-4f2a')).toBe(
			'Web visitor · 4f2a',
		);
	});
	it('names another channel by its label', () => {
		expect(displayName(null, 'telegram', 'tg-1234')).toBe('Telegram user · 1234');
	});
});

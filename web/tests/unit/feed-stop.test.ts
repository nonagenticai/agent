// The staff conversation pane's feed contract: a pane handed frames by a caller must say when that feed
// ended in error, or it keeps looking live while nothing arrives (2026-12 review, W-02).
import { describe, expect, it } from 'vitest';
import { feedStopped } from '../../src/lib/support/feed-stop';

describe('feedStopped', () => {
	it('names the failure and what to do, never an empty message', () => {
		expect(feedStopped(new Error('stream closed by the gateway'))).toBe(
			'The live feed stopped: stream closed by the gateway. Reopen the conversation to resync.',
		);
	});

	it('states the end without a reason when the rejection carries none', () => {
		expect(feedStopped(undefined)).toBe('The live feed stopped. Reopen the conversation to resync.');
		expect(feedStopped(new Error(''))).not.toContain('(: ');
	});
});

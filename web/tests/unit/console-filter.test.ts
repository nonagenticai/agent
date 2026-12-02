// The console's filter predicates. The text search must match the activity sentence a row renders
// (plain()), and the Activity panel now receives the same filtered set as the lanes.
import { describe, expect, it } from 'vitest';
import type { BusEvent } from '../../src/lib/api/types/live';
import { matches, plain, type ConsoleFilter } from '../../src/lib/live/console/bus';

function event(over: Partial<BusEvent['envelope']> = {}, payload: Record<string, unknown> = {}): BusEvent {
	return {
		stream: 'customer-bus',
		entry_id: '1-0',
		consumer_group: 'interaction',
		acked: true,
		envelope: {
			id: 'e1',
			topic: 'order-support.returns.request.qualified',
			from: 'interaction',
			correlation_id: 'case-1',
			published_at_ms: 1,
			payload,
			tenant_id: 't1',
			job: 'job-1',
			...over,
		},
	};
}

const filter = (over: Partial<ConsoleFilter> = {}): ConsoleFilter => ({
	caseId: '',
	env: '',
	text: '',
	badOnly: false,
	...over,
});
const envOfCase = new Map<string, string>();

describe('matches', () => {
	it('finds an event by the activity sentence the row renders', () => {
		const e = event({}, { activity: 'refund_request', channel: 'web_chat', env: 'prod' });
		expect(plain(e)).toContain('refund request');
		expect(matches(e, filter({ text: 'refund request' }), envOfCase)).toBe(true);
	});

	it('still filters by case, env and failure state', () => {
		const ok = event({}, { activity: 'order_status', channel: 'web_chat', env: 'prod' });
		const failed = event(
			{ topic: 'order-support.returns.op.result' },
			{
				operation: 'order.read',
				code: 'upstream_unavailable',
				state: 'failed',
				instance_id: 'i1',
				latency_ms: 12,
			},
		);
		expect(matches(ok, filter({ caseId: 'case-2' }), envOfCase)).toBe(false);
		expect(matches(ok, filter({ env: 'test' }), envOfCase)).toBe(false);
		expect(matches(ok, filter({ badOnly: true }), envOfCase)).toBe(false);
		expect(matches(failed, filter({ badOnly: true }), envOfCase)).toBe(true);
	});
});

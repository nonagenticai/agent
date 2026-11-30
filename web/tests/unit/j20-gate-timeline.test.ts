// GATE-1 (web half): the case page reads a gate step's `verdicts`; an ids-only event (old rows, or a gate log row
// that is gone) must not crash it. The API now projects `verdict`/`latency_ms`/`verdicts` from the gate log.
import { describe, expect, it } from 'vitest';
import type { CaseDetail, TimelineEvent } from '$lib/api/types/runtime';
import { turnsOf } from '$lib/runtime/J20-case-story';

function detail(timeline: unknown[]): CaseDetail {
	return {
		case: {} as CaseDetail['case'],
		timeline: timeline as TimelineEvent[],
		envelope: {},
	};
}

const message = {
	kind: 'message',
	at: '2026-11-30T00:00:00Z',
	from: 'customer',
	author: 'customer',
	text: 'The charger caught fire and burned my hand.',
};

describe('the J20 gate step', () => {
	it('does not throw when an old gate event carries no verdicts', () => {
		const turns = turnsOf(
			detail([
				message,
				{
					kind: 'gate',
					at: '2026-11-30T00:00:01Z',
					point: 'P1',
					decision: 'handover',
					cause: 'fired',
					deciding: ['B1'],
					evaluation_id: 34,
				},
			]),
		);
		expect(turns).toHaveLength(1);
		const turn = turns[0]!;
		expect(turn.steps.filter((e) => e.kind === 'gate')).toHaveLength(1);
		expect(turn.qualified).toBeNull();
	});

	it('reads the verdicts the API projects from the gate log', () => {
		const turns = turnsOf(
			detail([
				message,
				{
					kind: 'gate',
					at: '2026-11-30T00:00:01Z',
					point: 'P1',
					verdict: 'handover',
					latency_ms: 42,
					verdicts: [
						{ key: 'GA', label: 'Which activity?', value: 'delivery:where_is_my_order', confidence: 1 },
						{ key: 'GO', label: 'Which object?', value: 'delivery', confidence: 0.99 },
						{ key: 'GM', label: 'Now, arranged or know?', value: 'do', confidence: 0.05 },
					],
				},
			]),
		);
		expect(turns[0]!.qualified).toEqual({
			activity: 'delivery:where_is_my_order',
			object: 'delivery',
			modality: 'do',
		});
	});
});

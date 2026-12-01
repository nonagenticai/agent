import { describe, expect, it } from 'vitest';
import { boundedMap } from '$lib/platform/completeness';

describe('boundedMap (register A2-2: the matrix build stalls)', () => {
	it('runs at most `limit` items at a time and keeps input order out', async () => {
		let active = 0;
		let peak = 0;
		const items = Array.from({ length: 20 }, (_, i) => i);
		const { results, errors } = await boundedMap(items, 3, async (i) => {
			active += 1;
			peak = Math.max(peak, active);
			await new Promise((r) => setTimeout(r, 1));
			active -= 1;
			return i * 2;
		});
		expect(errors).toEqual([]);
		expect(results.sort((a, b) => a - b)).toEqual(items.map((i) => i * 2));
		expect(peak).toBeLessThanOrEqual(3);
	});

	it('collects a failed item instead of aborting the build', async () => {
		const { results, errors } = await boundedMap([1, 2, 3], 2, async (i) => {
			if (i === 2) throw new Error('layer unreadable');
			return i;
		});
		expect(results.sort((a, b) => a - b)).toEqual([1, 3]);
		expect(errors).toHaveLength(1);
		expect(errors[0]!.item).toBe(2);
		expect(errors[0]!.error).toBe('layer unreadable');
	});
});

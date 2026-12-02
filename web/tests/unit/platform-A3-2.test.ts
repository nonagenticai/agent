import { describe, expect, it } from 'vitest';
import {
	pendingEditCount,
	priorRowSumWith,
	stagedChannel,
	stagedWeight,
} from '$lib/journey/P8JourneyDesigner';

describe('priorRowSumWith (register A3-2: priors save together, the Σ follows the screen)', () => {
	const priors = [
		{ theme: 'upset', stage: 'pre', weight: 0.4 },
		{ theme: 'upset', stage: 'during', weight: 0.6 },
		{ theme: 'calm', stage: 'pre', weight: 1 },
	];

	it('sums the saved weights when nothing is pending', () => {
		expect(priorRowSumWith(priors, ['pre', 'during', 'post'], 'upset', {})).toBe(1);
	});

	it('counts a pending edit in place of the saved weight', () => {
		expect(priorRowSumWith(priors, ['pre', 'during'], 'upset', { 'upset\u0000during': 0.2 })).toBe(0.6);
	});

	it('treats a pending zero as a real edit (the row loses that weight)', () => {
		expect(priorRowSumWith(priors, ['pre', 'during'], 'upset', { 'upset\u0000pre': 0 })).toBe(0.6);
	});

	it('ignores pending edits of another theme', () => {
		expect(priorRowSumWith(priors, ['pre'], 'calm', { 'upset\u0000pre': 0 })).toBe(1);
	});
});

describe('staged template edits (register A3-2: weights and channel statuses save together)', () => {
	it('shows the stored weight until an edit is staged', () => {
		expect(stagedWeight(40, {}, 'upset')).toBe(40);
		expect(stagedWeight(40, { upset: 70 }, 'upset')).toBe(70);
	});

	it('shows a staged zero as a real edit', () => {
		expect(stagedWeight(40, { upset: 0 }, 'upset')).toBe(0);
	});

	it("ignores another row's staged weight", () => {
		expect(stagedWeight(40, { calm: 5 }, 'upset')).toBe(40);
	});

	it('shows the staged channel status, else the stored one', () => {
		expect(stagedChannel('v1', {}, 'web')).toBe('v1');
		expect(stagedChannel('v1', { web: 'later' }, 'web')).toBe('later');
	});

	it('counts both maps for the Save label and disabled state', () => {
		expect(pendingEditCount({}, {})).toBe(0);
		expect(pendingEditCount({ a: 1 }, { b: 'v1' })).toBe(2);
	});
});

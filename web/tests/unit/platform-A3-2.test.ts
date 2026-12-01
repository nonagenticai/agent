import { describe, expect, it } from 'vitest';
import { priorRowSumWith } from '$lib/journey/P8JourneyDesigner';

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

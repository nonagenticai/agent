// The support stream's retry pacing (CS-102, live audit 2026-12-01): a failing stream backs off exponentially, is
// capped, is jittered (50–100 % of the step) and never returns a negative or NaN delay.
import { describe, expect, it } from 'vitest';
import { backoffDelay } from '$lib/support/backoff';

describe('backoffDelay', () => {
	it('doubles per attempt from the base', () => {
		const full = () => 1;
		expect(backoffDelay(0, {}, full)).toBe(1_000);
		expect(backoffDelay(1, {}, full)).toBe(2_000);
		expect(backoffDelay(3, {}, full)).toBe(8_000);
	});

	it('jitters to 50–100 % of the step', () => {
		expect(backoffDelay(2, {}, () => 0)).toBe(2_000); // 4 s step, half
		expect(backoffDelay(2, {}, () => 1)).toBe(4_000); // 4 s step, full
		const mid = backoffDelay(2, {}, () => 0.5);
		expect(mid).toBeGreaterThan(2_000);
		expect(mid).toBeLessThan(4_000);
	});

	it('caps the delay and never exceeds it', () => {
		expect(backoffDelay(20, {}, () => 1)).toBe(30_000);
		expect(backoffDelay(20, {}, () => 0)).toBe(15_000); // half of the cap, still capped
		expect(backoffDelay(40, { capMs: 5_000 }, () => 1)).toBe(5_000);
	});

	it('treats a missing or bad attempt and random as the safe end', () => {
		expect(backoffDelay(-3, {}, () => 1)).toBe(1_000);
		expect(backoffDelay(Number.NaN, {}, () => 0)).toBe(500);
		expect(backoffDelay(0, {}, () => Number.NaN)).toBe(1_000);
	});
});

import { cleanup, fireEvent, render, screen } from '@testing-library/svelte';
import { tick } from 'svelte';
import { afterEach, describe, expect, it, vi } from 'vitest';

const api = vi.hoisted(() => ({
	refineGateOption: vi.fn(async () => ({})),
	setGateRule: vi.fn(async () => ({})),
	setGateThreshold: vi.fn(async () => ({})),
	setGateCustomerReply: vi.fn(async () => ({})),
	deleteGateQuestion: vi.fn(async () => {}),
}));
vi.mock('$lib/app.svelte', () => ({
	api: () => api,
	guard: async (fn: () => Promise<unknown>) => {
		await fn();
		return true;
	},
}));

import GateDrawer from '../../src/routes/admin/jobs/[job]/gates/GateDrawer.svelte';
import type { EffGateQuestion } from '../../src/lib/api/types/ontology';

afterEach(cleanup);

const rule = {
	fire_when: 'gte' as const,
	threshold: 0.7,
	fire_values: null,
	min_confidence: 0.7,
	margin: null,
};

const safetyGate: EffGateQuestion = {
	key: 'B7',
	group: 'safety',
	layer: 'base',
	point: 'P1',
	type: 'choice',
	question: 'Does the message describe a safety risk?',
	options: [
		['low', 'Low'],
		['medium', 'Medium'],
		['high', 'High'],
	].map(([key, label]) => ({
		key: key!,
		label: label!,
		description: '',
		generated: false,
		base_label: label!,
		hidden: false,
		refined: false,
		verdicts: 0,
	})),
	generated_from: null,
	threshold: 'top ≥ 0.7',
	threshold_value: 0.7,
	fail: 'closed',
	safety: true,
	effect: 'Fires → hand over to a person.',
	rule,
	action: 'handover',
	tools: null,
	origin: 'platform',
	updated_by: null,
	updated_at: '2026-12-15T00:00:00Z',
	customer_reply: null,
	customer_reply_default: null,
	base_threshold_value: 0.7,
	threshold_refined: false,
	base_rule: rule,
	rule_refined: false,
	stats: {
		verdicts_7d: 0,
		fail_open: 0,
		fail_closed: 0,
		below_threshold: 0,
		latency_p50_ms: null,
		latency_p95_ms: null,
		timeouts: 0,
	},
	enabled: true,
};

describe('safety gate job refinements (GATEPOLICY-6)', () => {
	it('GATEPOLICY-6: a job designer can hide options and edit the rule/threshold of a safety gate, labelled fail-closed by default', async () => {
		render(GateDrawer, {
			open: true,
			gate: safetyGate,
			canWrite: true,
			onchanged: async () => {},
		});
		await tick();
		await new Promise((r) => setTimeout(r, 0));
		await tick();

		expect(screen.getByText(/safety gate · fail-closed default/i)).toBeTruthy();
		expect(screen.getByRole('img', { name: 'Safety gate: fails closed by default' })).toBeTruthy();
		expect(screen.queryByText(/D29|cannot be hidden|fixed by the template/i)).toBeNull();

		const hides = screen.getAllByRole('button', { name: 'Hide' }) as HTMLButtonElement[];
		expect(hides).toHaveLength(3);
		expect(hides.every((b) => !b.disabled)).toBe(true);
		await fireEvent.click(hides[0]!);
		await tick();
		expect(api.refineGateOption).toHaveBeenCalledWith('B7', 'low', { hidden: true });

		const threshold = document.querySelector('input[aria-label="B7 threshold"]') as HTMLInputElement | null;
		expect(threshold).toBeTruthy();
		expect(threshold!.disabled).toBe(false);

		const ruleThreshold = document.querySelector(
			'input[aria-label="B7 rule threshold"]',
		) as HTMLInputElement | null;
		expect(ruleThreshold).toBeTruthy();
		expect(ruleThreshold!.disabled).toBe(false);
		await fireEvent.input(ruleThreshold!, { target: { value: '0.9' } });
		await tick();
		const saveRule = screen.getByRole('button', { name: 'Save rule to draft' }) as HTMLButtonElement;
		expect(saveRule.disabled).toBe(false);
		await fireEvent.click(saveRule);
		await tick();
		expect(api.setGateRule).toHaveBeenCalledWith(
			'B7',
			expect.objectContaining({ fire_when: 'gte', threshold: 0.9 }),
		);
	});
});

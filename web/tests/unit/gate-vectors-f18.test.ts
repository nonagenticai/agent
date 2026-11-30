// F-18: the shared corpus (proof/vectors/agent-vectors.json) that the Rust test in
// crates/agent-api/src/job_design/gates/evaluate.rs and the Lean model also assert. Probabilities are in
// eighths of the total, so top − second and the rule margin are exact in f64 (no 0.1 + 0.2 rounding trap).
import { readFileSync } from 'node:fs';
import { join } from 'node:path';
import { describe, expect, it } from 'vitest';
import { answerMargin, applyRule, decide } from '$lib/ontology/gateRules';
import type { GateAction, GateDecision, GateRule } from '$lib/api/types/ontology';

const corpus = JSON.parse(readFileSync(join('..', 'proof', 'vectors', 'agent-vectors.json'), 'utf8')) as {
	gate_action: { action: GateAction; expected: GateDecision }[];
	gate_margin: { margin: number | null; top: number; second: number; fires: boolean }[];
};

const rule = (margin: number | null): GateRule => ({
	fire_when: 'in',
	threshold: null,
	fire_values: ['issue'],
	min_confidence: null,
	margin,
});

describe('the gate action and margin corpus (F-18)', () => {
	it('decides every action as the shared corpus says', () => {
		expect(corpus.gate_action).toHaveLength(8);
		for (const row of corpus.gate_action) {
			expect(decide([row.action]), row.action).toBe(row.expected);
		}
	});

	it('fires a choice answer only when top minus second reaches the rule margin', () => {
		expect(corpus.gate_margin.length).toBeGreaterThan(0);
		for (const row of corpus.gate_margin) {
			const answer = {
				value: 'issue',
				measure: row.top / 8,
				confidence: row.top / 8,
				margin: answerMargin([{ p: row.top / 8 }, { p: row.second / 8 }]),
			};
			const fired = applyRule(rule(row.margin == null ? null : row.margin / 8), answer, 'open', 'block');
			expect(fired.fired, JSON.stringify(row)).toBe(row.fires);
		}
	});
});

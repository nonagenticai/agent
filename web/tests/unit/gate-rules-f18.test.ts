// F-18 (spec 17): the richer gate actions and the choice / score margin, mirrored 1:1 by
// crates/agent-api/src/job_design/gates/evaluate.rs (`decides_every_gate_action`,
// `margin_below_the_rule_does_not_fire`).
import { describe, expect, it } from 'vitest';
import { answerMargin, applyRule, decide, ruleError, ruleSummary } from '../../src/lib/ontology/gateRules';
import type { GateAction, GateDecision, GateRule } from '../../src/lib/api/types/ontology';

const rule = (margin: number | null): GateRule => ({
	fire_when: 'in',
	threshold: null,
	fire_values: ['issue'],
	min_confidence: null,
	margin,
});

describe('gate actions and margin (F-18)', () => {
	it('maps every gate action to its decision', () => {
		const cases: [GateAction, GateDecision][] = [
			['handover', 'handover'],
			['offer_human', 'handover'],
			['block', 'block'],
			['confirm', 'block'],
			['redact_warn', 'block'],
			['fallback', 'block'],
			['annotate', 'allow'],
			['route_hint', 'allow'],
		];
		for (const [action, want] of cases) expect(decide([action]), action).toBe(want);
		expect(decide(['route_hint', 'confirm', null]), 'annotate-strength never masks a block').toBe('block');
		expect(decide(['offer_human', 'confirm'])).toBe('handover');
	});

	it('does not fire a choice answer under the margin, and fires at or above it', () => {
		const probabilities = [{ p: 0.5 }, { p: 0.25 }, { p: 0.25 }];
		const margin = answerMargin(probabilities);
		expect(margin, 'top 0.5 − second 0.25').toBe(0.25);
		const answer = { value: 'issue', measure: 0.5, confidence: 0.5, margin };
		expect(applyRule(rule(0.3), answer, 'closed', 'block'), 'under the margin: no fire, not unsure').toEqual({
			fired: false,
			unsure: false,
			action: null,
		});
		expect(applyRule(rule(0.25), answer, 'open', 'block'), 'at the margin fires').toEqual({
			fired: true,
			unsure: false,
			action: 'block',
		});
		expect(applyRule(rule(0.2), answer, 'open', 'block').fired, 'above the margin fires').toBe(true);
		expect(applyRule(rule(null), answer, 'open', 'block').fired, 'no margin: any answer fires').toBe(true);
		expect(answerMargin([])).toBeNull();
		expect(answerMargin([{ p: 0.6 }]), "one option's margin is its own probability").toBe(0.6);
		expect(ruleError({ type: 'choice', options: [] }, rule(1.4))).toBe(
			'The margin is between 0 and 1 (blank: any).',
		);
		expect(ruleError({ type: 'noul', options: [] }, rule(0.2))).toBe(
			'A margin only applies to choice and score questions.',
		);
		expect(ruleError({ type: 'choice', options: [] }, rule(0.2))).toBeNull();
		expect(ruleSummary('choice', rule(0.2))).toContain('margin ≥ 0.2');
	});
});

// A context space with no bound procedure is valid: the qualifier answers or hands over. It must never render the
// empty-name `…/procedures/` href that 404s (live audit 2026-12-01: all five cards pointed there).
import { describe, expect, it } from 'vitest';
import { procedureHref } from '../../src/routes/admin/jobs/[job]/procedures/view';

describe('procedureHref', () => {
	it('links a bound procedure', () => {
		expect(procedureHref('customer_care_agent', 'delivery_problem')).toBe(
			'/admin/jobs/customer_care_agent/procedures/delivery_problem',
		);
	});
	it('never produces the empty-name href', () => {
		expect(procedureHref('customer_care_agent', '')).toBeNull();
		expect(procedureHref('customer_care_agent', '   ')).toBeNull();
		expect(procedureHref('customer_care_agent', null)).toBeNull();
	});
});

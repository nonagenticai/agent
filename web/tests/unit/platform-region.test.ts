// D111 region sub-layers: the create body carries the parent's scope and its industry/department
// coordinates, so a sub-layer lands in its parent's family rather than becoming a sibling.
import { describe as group, expect, it } from 'vitest';
import { regionLayerInput } from '../../src/lib/platform/layers-P4';

group('regionLayerInput', () => {
	it('a base parent maps to base + region only', () => {
		expect(regionLayerInput({ scope: 'base' }, 'nl', ' Netherlands ')).toEqual({
			scope: 'base',
			industry: undefined,
			department: undefined,
			region: 'nl',
			label: 'Netherlands',
		});
	});

	it('an industry parent keeps its industry', () => {
		expect(regionLayerInput({ scope: 'industry', industry: 'retail' }, 'de', 'Germany')).toEqual({
			scope: 'industry',
			industry: 'retail',
			department: undefined,
			region: 'de',
			label: 'Germany',
		});
	});

	it('a department parent keeps its industry and department', () => {
		expect(
			regionLayerInput(
				{ scope: 'industry_dept', industry: 'retail', department: 'returns' },
				'be',
				'Belgium',
			),
		).toEqual({
			scope: 'industry_dept',
			industry: 'retail',
			department: 'returns',
			region: 'be',
			label: 'Belgium',
		});
	});
});

// J14 conflict preview helpers: projected rows, the headline/states and the selection key.
import { describe, expect, it } from 'vitest';
import type { ConflictPreview, ProjectedConflict } from '../../src/lib/api/types/release';
import {
	adoptKey,
	previewHeadline,
	previewLines,
	previewState,
} from '../../src/lib/release/conflict-preview';

const projected = (over: Partial<ProjectedConflict> = {}): ProjectedConflict => ({
	kind: 'base_removed',
	object: 'context_space',
	key: 'retail:faq:shipping',
	tenant_row: 'override',
	detail: 'The release removed the base context space “retail:faq:shipping”.',
	base_hash_before: 'sha256:old',
	base_hash_after: null,
	base_before: { key: 'retail:faq:shipping', label: 'Shipping questions' },
	base_after: null,
	cause: { kind: 'template_upgrade', layer: 'industry_dept/retail/customer_service', from: 'v2', to: 'v3' },
	...over,
});

const preview = (over: Partial<ConflictPreview> = {}): ConflictPreview => ({
	adopt_pins: ['industry_dept/retail/customer_service'],
	pins: [{ layer: 'industry_dept/retail/customer_service', version: 3 }],
	conflicts: [],
	warnings: [],
	blocks: [],
	...over,
});

describe('conflict preview helpers', () => {
	it('maps a projected conflict to display labels and a readable cause', () => {
		const [line] = previewLines([projected()]);
		expect(line).toMatchObject({
			kind: 'The template removed this',
			object: 'Context space',
			key: 'retail:faq:shipping',
			mine: 'your override',
			cause: 'Template upgrade industry_dept/retail/customer_service v2 → v3',
		});
		expect(line!.detail).toMatch(/removed the base/);
		expect(previewLines([])).toEqual([]);
	});

	it('states the empty, conflicts, warnings and compile-blocked cases', () => {
		const empty = preview();
		expect(previewState(empty)).toBe('empty');
		expect(previewHeadline(empty)).toBe('No conflicts with this selection');

		const one = preview({ conflicts: [projected()] });
		expect(previewState(one)).toBe('conflicts');
		expect(previewHeadline(one)).toBe('This selection would raise 1 conflict with your refinements.');

		const both = preview({
			conflicts: [projected(), projected({ key: 'other' })],
			warnings: [projected({ kind: 'excluded_by_rule' })],
		});
		expect(previewState(both)).toBe('conflicts');
		expect(previewHeadline(both)).toBe(
			'This selection would raise 2 conflicts and 1 warning with your refinements.',
		);

		const onlyWarning = preview({ warnings: [projected({ kind: 'excluded_by_rule' })] });
		expect(previewState(onlyWarning)).toBe('conflicts');
		expect(previewHeadline(onlyWarning)).toBe(
			'This selection would raise 0 conflicts and 1 warning with your refinements.',
		);

		const blocked = preview({
			conflicts: [projected()],
			blocks: [{ path: 'bundle.requires', message: 'a required route is missing' }],
		});
		expect(previewState(blocked)).toBe('blocked');
		expect(previewHeadline(blocked)).toBe(
			'This selection does not compile: 1 problem must be fixed before cutting.',
		);
	});

	it('adoptKey ignores order and duplicates and changes with the ticks', () => {
		expect(adoptKey(['b', 'a'])).toBe(adoptKey(['a', 'b', 'a']));
		expect(adoptKey(['a'])).not.toBe(adoptKey(['a', 'b']));
		expect(adoptKey([])).toBe('');
	});
});

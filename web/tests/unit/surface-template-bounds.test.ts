// Slot bound rules mirrored from `surface_template.rs`: integer and number slots take whole bounds inside the
// i64 range `[-2^63, 2^63)` only; the stored template stores bounds as integers.
import { describe, expect, it } from 'vitest';
import { SURFACE_CATALOG_ID, validateSlot, validateTemplate } from '../../src/lib/surfaces/template';
import type { SurfaceSlot, SurfaceSlotType } from '../../src/lib/api/types/interaction';

const BOUND_ERROR = 'a slot bound must be a whole number: the stored template stores bounds as integers only';
const I64_MIN = -(2 ** 63);
const I64_MAX_EXCLUSIVE = 2 ** 63;
// The largest f64 below 2^63 (the ULP there is 1024); the next representable value below -2^63 is 2048 lower.
const BELOW_I64_MAX = 2 ** 63 - 1024;
const BELOW_I64_MIN = -(2 ** 63) - 2048;

const kinds: readonly SurfaceSlotType[] = ['integer', 'number'];
const slot = (type: SurfaceSlotType, min?: number, max?: number): SurfaceSlot => ({ type, min, max });

describe('slot bounds mirror the server whole-number i64 rule', () => {
	it('refuses fractional bounds for integer and number slots', () => {
		for (const type of kinds) {
			expect(validateSlot(slot(type, 1, 2000.5)), `${type} max 2000.5`).toContain(BOUND_ERROR);
			expect(validateSlot(slot(type, 2000.5, 3000)), `${type} min 2000.5`).toContain(BOUND_ERROR);
			const errors = validateTemplate({
				key: 'card',
				description: '',
				catalog: SURFACE_CATALOG_ID,
				slots: { seats: slot(type, 1, 2000.5) },
				components: [{ id: 'root', component: 'Text', text: 'Hi' }],
			});
			expect(errors).toContain(`slot seats: ${BOUND_ERROR}`);
		}
	});

	it('refuses whole bounds outside the i64 range for integer and number slots', () => {
		for (const type of kinds) {
			expect(validateSlot(slot(type, 1, 1e20)), `${type} 1e20`).toContain(BOUND_ERROR);
			expect(validateSlot(slot(type, -1e20, 1)), `${type} -1e20`).toContain(BOUND_ERROR);
			expect(validateSlot(slot(type, 1, I64_MAX_EXCLUSIVE)), `${type} 2^63`).toContain(BOUND_ERROR);
			expect(validateSlot(slot(type, BELOW_I64_MIN, 1)), `${type} below -2^63`).toContain(BOUND_ERROR);
		}
	});

	it('accepts whole bounds inside the i64 range, including both edges', () => {
		for (const type of kinds) {
			expect(validateSlot(slot(type, 1, 2000)), `${type} 1..2000`).toEqual([]);
			expect(validateSlot(slot(type, I64_MIN, BELOW_I64_MAX)), `${type} i64 edges`).toEqual([]);
			expect(validateSlot(slot(type, -0, 0)), `${type} -0`).toEqual([]);
		}
	});

	it('keeps the existing finite and ordering rules', () => {
		for (const type of kinds) {
			expect(validateSlot(slot(type, Number.NaN, 1)), `${type} NaN`).toEqual([
				'a bound must be a finite number',
			]);
			expect(validateSlot(slot(type, 1, Number.POSITIVE_INFINITY)), `${type} inf`).toEqual([
				'a bound must be a finite number',
			]);
			expect(validateSlot(slot(type, 5, 2)), `${type} min>max`).toEqual(['min is above max']);
		}
	});
});

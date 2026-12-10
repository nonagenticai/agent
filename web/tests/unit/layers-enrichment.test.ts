// The platform/layers page's optional enrichment reads (2026-12 review, W-06): the page works without them,
// but an empty selector must read as "could not be read", never as "none defined".
import { describe, expect, it } from 'vitest';
import { ENRICHMENTS, enrichmentNote } from '../../src/routes/platform/layers/enrichment';

describe('enrichmentNote', () => {
	it('says nothing when every enrichment read succeeded', () => {
		expect(enrichmentNote([])).toBeNull();
	});

	it("names every failed read once, in the page's words", () => {
		expect(enrichmentNote(['regions', 'rollups', 'regions'])).toBe(
			'regions, layer rollups could not be read — the selectors that use them are incomplete, not empty.',
		);
	});

	it('covers every enrichment the page reads', () => {
		expect(Object.keys(ENRICHMENTS).sort()).toEqual([
			'archetypes',
			'regions',
			'rollups',
			'targets',
			'templates',
		]);
	});
});

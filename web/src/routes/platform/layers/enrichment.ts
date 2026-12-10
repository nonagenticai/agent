/** The platform/layers page's enrichment reads: rollups, compile targets, templates, archetypes, regions.
 *
 * The page works without them — the 2026-12 review kept them optional — but a failed read leaves a selector
 * empty, and an empty selector reads as "none defined". It must read as "could not be read" instead.
 */
export const ENRICHMENTS = {
	rollups: 'layer rollups',
	targets: 'compile targets',
	templates: 'job templates',
	archetypes: 'department archetypes',
	regions: 'regions',
} as const;

export type Enrichment = keyof typeof ENRICHMENTS;

/** The one line the page shows when enrichment reads failed (`null`: none failed, say nothing). */
export function enrichmentNote(failed: readonly Enrichment[]): string | null {
	if (failed.length === 0) return null;
	const named = [...new Set(failed)].map((k) => ENRICHMENTS[k]).join(', ');
	return `${named} could not be read — the selectors that use them are incomplete, not empty.`;
}

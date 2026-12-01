// T10 catalogue search & sort — the pure half of the "Connect another system" table, kept out of the page so it can
// be unit-tested. Search reads what a person sees on the row (label, key@version, vendor, auth) plus the operation
// keys the template implements; sort offers readiness (share of the job's required operations implemented) and label.
import type { SystemCatalogueRow } from '$lib/api/types/connectors';

export type CatalogueSort = 'fit' | 'label';

/** Readiness: the share of the job's required operations this template implements (0 when the job has none). */
export function readinessOf(r: SystemCatalogueRow): number {
	return r.required_total > 0 ? r.implements_required / r.required_total : 0;
}

/** Every whitespace-separated word must appear somewhere on the row — "shopify order.create" narrows, not widens. */
export function catalogueMatches(r: SystemCatalogueRow, q: string): boolean {
	const words = q.trim().toLowerCase().split(/\s+/).filter(Boolean);
	if (!words.length) return true;
	const hay = [
		r.label,
		r.key,
		r.version,
		`${r.key}@${r.version}`,
		r.vendor,
		r.auth_kind,
		...(r.implements ?? []),
	]
		.join(' ')
		.toLowerCase();
	return words.every((w) => hay.includes(w));
}

/** A new array in the requested order; `fit` keeps the server's ranking on ties. */
export function sortCatalogue(rows: SystemCatalogueRow[], sort: CatalogueSort): SystemCatalogueRow[] {
	const copy = [...rows];
	if (sort === 'label') {
		return copy.sort((a, b) => a.label.localeCompare(b.label) || a.key.localeCompare(b.key));
	}
	return copy.sort(
		(a, b) => readinessOf(b) - readinessOf(a) || b.implements_required - a.implements_required,
	);
}

export function queryCatalogue(
	rows: SystemCatalogueRow[],
	q: string,
	sort: CatalogueSort,
): SystemCatalogueRow[] {
	return sortCatalogue(
		rows.filter((r) => catalogueMatches(r, q)),
		sort,
	);
}

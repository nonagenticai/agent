// T10 catalogue search & sort (B4-3): the pure filter the systems page runs, so reloads and links keep a query.
import { describe, expect, it } from 'vitest';
import {
	catalogueMatches,
	queryCatalogue,
	readinessOf,
	sortCatalogue,
} from '../../src/lib/connectors/catalogue-query';
import type { SystemCatalogueRow } from '../../src/lib/api/types/connectors';

const row = (p: Partial<SystemCatalogueRow>): SystemCatalogueRow =>
	({
		key: 'shopify',
		version: '2',
		label: 'Shopify',
		vendor: 'shopify',
		scope: 'platform',
		status: 'active',
		transport: 'http',
		auth_kind: 'api_key',
		credential_schema: [],
		implements_required: 2,
		required_total: 4,
		implements_total: 8,
		stub_capable: true,
		...p,
	}) as SystemCatalogueRow;

const rows = [
	row({ key: 'shopify', label: 'Shopify', vendor: 'shopify', implements_required: 2, required_total: 4 }),
	row({
		key: 'zendesk',
		label: 'Zendesk',
		vendor: 'zendesk',
		implements_required: 4,
		required_total: 4,
		implements: ['ticket.create', 'ticket.read'],
	}),
	row({
		key: 'generic_rest',
		label: 'Custom REST',
		vendor: 'you',
		implements_required: 0,
		required_total: 4,
	}),
];

describe('catalogue search', () => {
	it('matches label, key@version, vendor, auth and implemented operations, case-insensitively', () => {
		expect(catalogueMatches(rows[0]!, 'shop')).toBe(true);
		expect(catalogueMatches(rows[0]!, 'SHOPIFY@2')).toBe(true);
		expect(catalogueMatches(rows[1]!, 'ticket.create')).toBe(true);
		expect(catalogueMatches(rows[1]!, 'api_key')).toBe(true);
		expect(catalogueMatches(rows[0]!, 'zendesk')).toBe(false);
	});

	it('narrows on every word rather than widening', () => {
		expect(catalogueMatches(rows[1]!, 'zendesk ticket')).toBe(true);
		expect(catalogueMatches(rows[1]!, 'zendesk shopify')).toBe(false);
	});

	it('an empty or blank query matches everything', () => {
		expect(catalogueMatches(rows[0]!, '')).toBe(true);
		expect(catalogueMatches(rows[0]!, '   ')).toBe(true);
	});
});

describe('catalogue sort', () => {
	it('readiness is the share of the job’s required operations, 0 when it has none', () => {
		expect(readinessOf(rows[1]!)).toBe(1);
		expect(readinessOf(rows[2]!)).toBe(0);
		expect(readinessOf(row({ required_total: 0, implements_required: 0 }))).toBe(0);
	});

	it('best fit sorts by readiness, highest first', () => {
		expect(sortCatalogue(rows, 'fit').map((r) => r.key)).toEqual(['zendesk', 'shopify', 'generic_rest']);
	});

	it('label sorts A–Z and leaves the input untouched', () => {
		const before = rows.map((r) => r.key);
		expect(sortCatalogue(rows, 'label').map((r) => r.label)).toEqual(['Custom REST', 'Shopify', 'Zendesk']);
		expect(rows.map((r) => r.key)).toEqual(before);
	});

	it('query applies search then sort', () => {
		expect(queryCatalogue(rows, 'zendesk', 'fit').map((r) => r.key)).toEqual(['zendesk']);
		expect(queryCatalogue(rows, 'no-such-thing', 'fit')).toEqual([]);
	});
});

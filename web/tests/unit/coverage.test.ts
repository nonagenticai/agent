// Task 12's gate, built with the skeleton: every spec 14 §2 page id is in the registry and every registry route
// has its +page.svelte (a placeholder until the area agent replaces it).
import { existsSync, readFileSync, readdirSync } from 'node:fs';
import { join } from 'node:path';
import { describe, expect, it } from 'vitest';
import { PAGES, PAGE_IDS, devPages, navFor, routesOf } from '../../src/lib/pages';
import { ROLE_KEYS } from '../../src/lib/api/types/core';
import { REDIRECTS } from '../../src/lib/redirects';

const fileOf = (route: string) => `src/routes${route}/+page.svelte`;

/** Every route file SvelteKit can serve a page from (including redirect-only `+page.ts` routes). */
function routePatterns(dir = 'src/routes', prefix: string[] = []): string[][] {
	const out: string[][] = [];
	for (const ent of readdirSync(dir, { withFileTypes: true })) {
		if (ent.isDirectory()) out.push(...routePatterns(join(dir, ent.name), [...prefix, ent.name]));
		else if (ent.name === '+page.svelte' || ent.name === '+page.ts' || ent.name === '+page.server.ts')
			out.push(prefix);
	}
	return out;
}

const ROUTE_PATTERNS = routePatterns();
const pathSegments = (href: string) =>
	href
		.split(/[?#]/)[0]!
		.replace(/^\/+|\/+$/g, '')
		.split('/')
		.filter(Boolean);
const matchesPattern = (path: string[], pattern: string[]) =>
	path.length === pattern.length && pattern.every((seg, i) => /^\[.+\]$/.test(seg) || seg === path[i]);
/** True when `href` names a route SvelteKit serves (dynamic segments match any segment). */
const resolvesToRoute = (href: string) => {
	const segs = pathSegments(href);
	return ROUTE_PATTERNS.some((p) => matchesPattern(segs, p));
};

const ALL_ROLES_SESSION = { superAdmin: true, member: true, effectiveRoles: ROLE_KEYS };
const SAMPLE_JOB = 'customer_care';

/** Every concrete href the sidebar (workspace, agent, studio and dev) renders for a full-role super_admin. */
function navHrefs(): string[] {
	const out: string[] = [];
	for (const scope of ['workspace', 'agent', 'studio'] as const)
		for (const g of navFor(ALL_ROLES_SESSION, SAMPLE_JOB, scope))
			for (const s of g.sections) for (const i of s.items) out.push(i.href);
	for (const i of devPages(ALL_ROLES_SESSION)) out.push(i.href);
	return [...new Set(out)];
}

/** The registry route id an href belongs to (dynamic segments match one segment). */
function routeIdOf(href: string): string | null {
	const segs = pathSegments(href);
	for (const p of PAGES)
		for (const r of routesOf(p)) if (matchesPattern(segs, pathSegments(r.route))) return r.route;
	return null;
}

describe('page registry covers spec 14 §2', () => {
	it('has exactly the 61 page ids of spec 14 §2 (L3, demo data, is gone) plus T14 (Company, D124), T15 (Identity procedures, A3), L4 (Talk to a job), L5 (Support), P21 (Industries), J27 (Surface templates) and admin-assistant (Job authoring assistant), each once', () => {
		const ids = PAGES.map((p) => p.id);
		expect(PAGE_IDS).toHaveLength(68);
		expect(new Set(ids).size).toBe(ids.length);
		expect([...ids].sort()).toEqual([...PAGE_IDS].sort());
	});

	it('every page route has a route file', () => {
		const missing = PAGES.flatMap((p) => routesOf(p).map((r) => [p.id, fileOf(r.route)] as const)).filter(
			([, f]) => !existsSync(f),
		);
		expect(missing).toEqual([]);
	});

	it('a tab page (hash) points at a route another page owns', () => {
		for (const p of PAGES.filter((x) => x.hash)) {
			expect(PAGES.some((o) => o.id !== p.id && o.route === p.route && !o.hash)).toBe(true);
		}
	});

	it('a placeholder names its own page id', () => {
		for (const p of PAGES)
			for (const r of routesOf(p)) {
				if (r.hash) continue;
				const src = readFileSync(fileOf(r.route), 'utf8');
				const m = /<PagePlaceholder id="([^"]+)"/.exec(src);
				if (m) expect(m[1], fileOf(r.route)).toBe(p.id);
			}
	});

	it('every non-detail page is reachable from the nav (or redirects to a route that is)', () => {
		const reached = new Set(
			navHrefs()
				.map(routeIdOf)
				.filter((r): r is string => !!r),
		);
		const navRoutes = new Set<string>();
		for (const p of PAGES) for (const r of routesOf(p)) if (r.inNav !== false) navRoutes.add(r.route);
		const reachable = (route: string) => {
			if (reached.has(route) || navRoutes.has(route)) return true;
			const target = REDIRECTS[route]?.split('?')[0];
			return !!target && (reached.has(target) || navRoutes.has(target));
		};
		const bad = PAGES.filter((p) => !p.detail && !p.hash)
			.filter((p) => !reachable(p.route))
			.map((p) => `${p.id} ${p.route}`);
		expect(bad).toEqual([]);
	});

	it('nav and crumb static hrefs resolve to a route file', () => {
		expect(resolvesToRoute('/platform')).toBe(true);
		const crumbsSrc = readFileSync('src/lib/shell/crumbs.ts', 'utf8');
		const crumbHrefs = [...crumbsSrc.matchAll(/href:\s*'([^']+)'/g)].map((m) => m[1]!);
		expect(crumbHrefs.length).toBeGreaterThan(0);
		const bad = [...navHrefs(), ...crumbHrefs].filter((h) => !resolvesToRoute(h));
		expect(bad).toEqual([]);
	});

	it('pages carry a milestone and a known area', () => {
		const areas = [
			'runtime',
			'tenant',
			'platform',
			'model',
			'connectors',
			'release',
			'journey',
			'ontology',
			'live',
			'authoring',
		];
		for (const p of PAGES) {
			expect(['M1', 'M2', 'M3', 'M4']).toContain(p.milestone);
			expect(areas).toContain(p.area);
		}
	});
});

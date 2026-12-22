// Agent completion slice (issues #211 and #219): console lifecycle actions call the new endpoints and a blank
// north-star label hides the tile.
import { describe, expect, it } from 'vitest';
import { httpB4 } from '../../src/lib/api/http/b4';
import { httpB8 } from '../../src/lib/api/http/b8';
import { northStarLabel } from '../../src/lib/runtime/J1-home';

describe('console lifecycle actions', () => {
	it('closeCase posts to the job case close route', async () => {
		const calls: [string, string, unknown][] = [];
		const req = ((verb: string, path: string, opts?: { body?: unknown }) => {
			calls.push([verb, path, opts?.body]);
			return Promise.resolve({});
		}) as never;
		const api = httpB4(req, () => 'my job');
		await api.closeCase('CS-1');
		expect(calls).toEqual([['POST', '/api/jobs/my%20job/cases/CS-1/close', undefined]]);
	});

	it('abandonGeneratorRun and abandonJobGeneratorRun post to the platform and job routes', async () => {
		const calls: [string, string, unknown][] = [];
		const req = ((verb: string, path: string, opts?: { body?: unknown }) => {
			calls.push([verb, path, opts?.body]);
			return Promise.resolve({});
		}) as never;
		const api = httpB8(req, () => 'my job');
		await api.abandonGeneratorRun(7);
		await api.abandonJobGeneratorRun(8);
		expect(calls).toEqual([
			['POST', '/api/platform/generator/runs/7/abandon', undefined],
			['POST', '/api/jobs/my%20job/generator/runs/8/abandon', undefined],
		]);
	});
});

describe('north star label', () => {
	it('hides an unset or blank label', () => {
		expect(northStarLabel('')).toBeNull();
		expect(northStarLabel('   ')).toBeNull();
		expect(northStarLabel(null)).toBeNull();
		expect(northStarLabel(undefined)).toBeNull();
	});
	it('keeps and trims a set label', () => {
		expect(northStarLabel(' Containment rate ')).toBe('Containment rate');
	});
});

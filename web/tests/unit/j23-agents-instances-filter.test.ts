// J23 agent instance filter (C4-3): the drawer's instance table lists one row per running process — hundreds for a
// busy agent — so the page narrows it by process name and state from the URL. An empty filter, and an unknown state
// from a hand-edited URL, must keep every row.
import { describe, expect, it } from 'vitest';
import { INSTANCE_STATES, filterInstances } from '../../src/lib/runtime/J23-agents';
import type { AgentInstance } from '../../src/lib/api/types/runtime';

const inst = (name: string, state: AgentInstance['state'] = 'running'): AgentInstance => ({
	name,
	state,
	started_at: null,
	restarts: 0,
	last_heartbeat: null,
});

const rows = [
	inst('agents-worker-7f9c-abcde', 'running'),
	inst('agents-worker-7f9c-fghij', 'restarting'),
	inst('agents-runner-5b2d-klmno', 'stopped'),
	inst('agents-runner-5b2d-pqrst', 'running'),
];

describe('agent instance filters', () => {
	it('no filter keeps every instance in its original order', () => {
		expect(filterInstances(rows, '', '')).toEqual(rows);
		expect(filterInstances(rows, '   ', '')).toEqual(rows);
	});

	it('name matches a case-insensitive substring', () => {
		expect(filterInstances(rows, 'WORKER', '').map((i) => i.name)).toEqual([
			'agents-worker-7f9c-abcde',
			'agents-worker-7f9c-fghij',
		]);
		expect(filterInstances(rows, 'pqrst', '').map((i) => i.name)).toEqual(['agents-runner-5b2d-pqrst']);
	});

	it('state keeps only that state and combines with the name', () => {
		expect(filterInstances(rows, '', 'running').map((i) => i.name)).toEqual([
			'agents-worker-7f9c-abcde',
			'agents-runner-5b2d-pqrst',
		]);
		expect(filterInstances(rows, 'runner', 'stopped').map((i) => i.name)).toEqual([
			'agents-runner-5b2d-klmno',
		]);
	});

	it('an unknown state behaves as no state filter (a hand-edited URL cannot empty the table)', () => {
		expect(filterInstances(rows, '', 'crashed')).toHaveLength(4);
	});

	it('drives the page count: the filtered length is what "N of M" shows', () => {
		expect(filterInstances(rows, 'runner', '')).toHaveLength(2);
		expect(INSTANCE_STATES).toEqual(['running', 'restarting', 'stopped']);
	});
});

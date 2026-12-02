// J25 tool list filters (C4-3): the page feeds one filtered array to both the tiles and the list, so the counts can
// never disagree with what is shown.
import { describe, expect, it } from 'vitest';
import { filterTools, toolSummary, type ToolRow } from '../../src/lib/connectors/J25-tools';

const cell = (runs: boolean, state = 'ok') =>
	({ state, runs, inherited: false, instance: null, target: null, why: '' }) as never;

const tool = (p: { key: string; side: 'R' | 'W'; prod?: boolean; test?: boolean; steps?: number }): ToolRow =>
	({
		key: p.key,
		op: { side_effect: p.side, required: true },
		def: null,
		steps: Array.from({ length: p.steps ?? 0 }, (_, i) => ({ step_number: i + 1 })),
		prod: cell(p.prod ?? true),
		test: cell(p.test ?? true),
		stats: null,
	}) as unknown as ToolRow;

const rows = [
	tool({ key: 'case.read', side: 'R', steps: 2 }),
	tool({ key: 'case.create', side: 'W' }),
	tool({ key: 'order.refund', side: 'W', prod: false }),
	tool({ key: 'order.read', side: 'R', test: false }),
];

describe('tool list filters', () => {
	it('all shows every tool; an unknown value behaves as all (a hand-edited URL cannot empty the page)', () => {
		expect(filterTools(rows, 'all')).toHaveLength(4);
		expect(filterTools(rows, 'bogus')).toHaveLength(4);
	});

	it('changes keeps writes, reads keeps reads', () => {
		expect(filterTools(rows, 'changes').map((r) => r.key)).toEqual(['case.create', 'order.refund']);
		expect(filterTools(rows, 'reads').map((r) => r.key)).toEqual(['case.read', 'order.read']);
	});

	it('attention keeps only a tool that cannot run in Production, matching its tile', () => {
		const attention = filterTools(rows, 'attention');
		expect(attention.map((r) => r.key)).toEqual(['order.refund']);
		expect(toolSummary(attention).blockedProd).toBe(attention.length);
	});

	it('tiles and list share one source: the summary counts the filtered rows', () => {
		const visible = filterTools(rows, 'reads');
		const sum = toolSummary(visible);
		expect(sum.total).toBe(visible.length);
		expect(sum.changes).toBe(0);
		expect(sum.inProcedures).toBe(1);
	});
});

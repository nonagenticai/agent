// J-Eval human scoring: an instrument with several human metrics scores each one by name and shows which are still
// open; an instrument with one human metric keeps its single unnamed score.
import { cleanup, fireEvent, render, screen, within } from '@testing-library/svelte';
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';

const api = vi.hoisted(() => ({
	evalInstruments: vi.fn(),
	evalCases: vi.fn(),
	evalMetrics: vi.fn(),
	evalVersions: vi.fn(),
	evalInstrumentRuns: vi.fn(),
	evalSignoffs: vi.fn(),
	evalClimbs: vi.fn(),
	evalAudits: vi.fn(),
	evalInstrumentRun: vi.fn(),
	evalRunResults: vi.fn(),
	setEvalHumanScore: vi.fn(),
}));
vi.mock('$lib/app.svelte', () => ({ api: () => api }));

import EvalsPage from '../../src/routes/admin/jobs/[job]/evals/+page.svelte';
import { session } from '../../src/lib/auth/session.svelte';
import type { Me } from '../../src/lib/api/types/core';

const DESIGNER: Me = {
	sub: 'u-1',
	actor: 'u-1',
	display_name: 'Designer One',
	super_admin: false,
	tenant: { id: '00000000-0000-7000-8000-000000000001', name: 'Tenant', status: 'active' },
	active_tenant: '00000000-0000-7000-8000-000000000001',
	roles: ['job_designer'],
	effective_roles: ['job_designer'],
	view_as: null,
};

const human = (key: string, label: string) => ({ key, label, grader_kind: 'human', role: 'quality' });

let row: Record<string, unknown>;

/** Open the page on the one instrument's one run; the results table's human-score cell. */
async function openRun(metrics: unknown[]) {
	api.evalMetrics.mockResolvedValue({ items: metrics });
	render(EvalsPage);
	await fireEvent.click(await screen.findByRole('button', { name: 'Two humans' }));
	await fireEvent.click(await screen.findByRole('button', { name: 'Report' }));
	await screen.findByRole('columnheader', { name: 'Human score' });
	return cell();
}

const cell = () => {
	const table = screen.getByRole('columnheader', { name: 'Human score' }).closest('table')!;
	return within(table.querySelector('tbody tr td:last-child') as HTMLElement);
};

beforeEach(() => {
	session.set({ sub: 'u-1', name: 'Designer One' }, DESIGNER);
	row = {
		case_id: 'c0000001-aaaa',
		rep: 0,
		status: 'pending_label',
		grade: {},
		latency_ms: 1,
		human_score: null,
		split: 'train',
	};
	const none = { items: [] };
	for (const m of [api.evalCases, api.evalVersions, api.evalSignoffs, api.evalClimbs, api.evalAudits])
		m.mockResolvedValue(none);
	api.evalInstruments.mockResolvedValue({
		items: [{ id: 'i1', name: 'Two humans', subject_kind: 'scripted', model_ref: 'm', status: 'ready' }],
	});
	api.evalInstrumentRuns.mockResolvedValue({
		items: [
			{
				id: 'r1',
				variant: 'baseline',
				status: 'complete',
				reps: 1,
				case_count: 1,
				created_at: '2027-01-01T00:00:00Z',
			},
		],
	});
	api.evalInstrumentRun.mockResolvedValue({
		run: {},
		report: {
			graded: 0,
			cases: 1,
			truncated: 0,
			pending_label: 1,
			noise_floor: null,
			headroom: null,
			cost: { unit: 'tokens', total: 0, unpriced: 0 },
			errors: { total: 0 },
			metrics: [],
			perf: [],
		},
		attempts: [],
	});
	api.evalRunResults.mockImplementation(async () => ({ items: [{ ...row }], held_out_hidden: 0 }));
});
afterEach(() => {
	cleanup();
	session.set(null, null);
	vi.clearAllMocks();
});

describe('human scores', () => {
	it('scores each human metric by name and shows the ones still open', async () => {
		api.setEvalHumanScore.mockImplementation(async (_i, _r, _c, _rep, input) => {
			const grade = { ...(row.grade as Record<string, number>), [input.metric]: input.score };
			const done = Object.keys(grade).length === 2;
			row = { ...row, grade, status: done ? 'ok' : 'pending_label', human_score: done ? input.score : null };
		});
		const first = await openRun([human('tone', 'Tone'), human('accuracy', 'Accuracy')]);
		expect(first.getAllByText('open')).toHaveLength(2);

		await fireEvent.input(first.getByLabelText('Tone score'), { target: { value: '0.7' } });
		await fireEvent.click(first.getAllByRole('button', { name: 'Score' })[0]!);
		await vi.waitFor(() => expect(cell().getAllByText('open')).toHaveLength(1));
		expect(api.setEvalHumanScore).toHaveBeenLastCalledWith('i1', 'r1', 'c0000001-aaaa', 0, {
			score: 0.7,
			metric: 'tone',
		});
		expect(cell().getByText('0.7')).toBeTruthy();
		expect(cell().queryByLabelText('Tone score')).toBeNull();

		await vi.waitFor(() =>
			expect((cell().getByRole('button', { name: 'Score' }) as HTMLButtonElement).disabled).toBe(false),
		);
		await fireEvent.input(cell().getByLabelText('Accuracy score'), { target: { value: '0.4' } });
		await fireEvent.click(cell().getByRole('button', { name: 'Score' }));
		await vi.waitFor(() => expect(cell().queryByText('open')).toBeNull());
		expect(api.setEvalHumanScore).toHaveBeenLastCalledWith('i1', 'r1', 'c0000001-aaaa', 0, {
			score: 0.4,
			metric: 'accuracy',
		});
		expect(cell().getByText('0.7')).toBeTruthy();
		expect(cell().getByText('0.4')).toBeTruthy();
	});

	it('does not send a cleared input as a score of 0', async () => {
		const c = await openRun([human('tone', 'Tone'), human('accuracy', 'Accuracy')]);
		const input = c.getByLabelText('Tone score');
		await fireEvent.input(input, { target: { value: '0.7' } });
		await fireEvent.input(input, { target: { value: '' } });
		await fireEvent.click(c.getAllByRole('button', { name: 'Score' })[0]!);
		expect(api.setEvalHumanScore).not.toHaveBeenCalled();
	});

	it('keeps the one unnamed score for a single human metric', async () => {
		api.setEvalHumanScore.mockImplementation(async (_i, _r, _c, _rep, input) => {
			row = { ...row, grade: { tone: input.score }, status: 'ok', human_score: input.score };
		});
		const c = await openRun([human('tone', 'Tone')]);
		expect(c.queryByText('open')).toBeNull();
		await fireEvent.input(c.getByRole('spinbutton'), { target: { value: '0.7' } });
		await fireEvent.click(c.getByRole('button', { name: 'Score' }));
		await vi.waitFor(() => expect(cell().getByText('0.7')).toBeTruthy());
		expect(api.setEvalHumanScore).toHaveBeenCalledWith('i1', 'r1', 'c0000001-aaaa', 0, { score: 0.7 });
	});
});

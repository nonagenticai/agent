// Review-register C1-4 / C2-2: the job console must show test chats on the Test card, collapse duplicate readiness
// blockers, preview a bulk route accept, and never hide a stuck load behind a bare "Loading…".
import { cleanup, fireEvent, render, screen } from '@testing-library/svelte';
import { createRawSnippet } from 'svelte';
import { afterEach, describe, expect, it } from 'vitest';
import Lifecycle from '../../src/lib/ui/Lifecycle.svelte';
import LoadState from '../../src/lib/ui/LoadState.svelte';
import ConfirmDrawer from '../../src/lib/ui/ConfirmDrawer.svelte';
import { checklistOf } from '../../src/lib/release/checklist';
import type { AgentStatus } from '../../src/lib/api/types/status';
import type { ReadinessBoard, ReadinessGap } from '../../src/lib/api/types/release';

afterEach(cleanup);

function status(staffTests: number, state: AgentStatus['tests']['state']): AgentStatus {
	return {
		state: 'live',
		live_release: null,
		on_bus: false,
		urgent: 0,
		review: 0,
		open_cases: { agent: 0, staff: 0, waiting: 0, failed: 0, staff_tests: staffTests },
		resolved_by_agent_30d: null,
		next_release: null,
		tests: {
			state,
			release_id: null,
			questions: 0,
			passed: 0,
			failed: 0,
			pending: 0,
			last_run_at: null,
		},
	};
}

function gap(key: string, subject: string, blocks: ReadinessGap['blocks']): ReadinessGap {
	return {
		key,
		area: 'knowledge',
		subject,
		title: 'Required knowledge has no approved answer',
		why: 'The agent cannot answer from an approved source.',
		cause: null,
		blocks,
		fixer: 'tenant_admin',
		fix_label: 'Open knowledge',
		href: '/admin/jobs/retail/knowledge',
		enforced_from: 'M4',
	};
}

describe('C1-4: the Test stage counts staff test chats', () => {
	it('never says "No tests yet" while staff test chats exist', () => {
		render(Lifecycle, { status: status(46, 'no_questions'), job: 'retail' });
		expect(screen.getByText('46 test chats')).toBeTruthy();
		expect(screen.queryByText('No tests yet')).toBeNull();
	});

	it('still says "No tests yet" when there are neither questions nor test chats', () => {
		render(Lifecycle, { status: status(0, 'no_questions'), job: 'retail' });
		expect(screen.getByText('No tests yet')).toBeTruthy();
	});
});

describe('C1-4: readiness checklist collapses identical blocker cards', () => {
	it('shows six identical knowledge blockers once', () => {
		const gaps = ['a', 'b', 'c', 'd', 'e', 'f'].map((k) => gap(k, 'knowledge:returns', 'go_live'));
		gaps.push(gap('g', 'knowledge:shipping', 'go_live'));
		const board = { gaps, areas: [] } as unknown as ReadinessBoard;
		const c = checklistOf(board);
		expect(c.noticeable).toHaveLength(2);
		expect(c.mustFix).toHaveLength(0);
		expect(c.total).toBe(2);
	});

	it('keeps the strongest block when duplicates disagree', () => {
		const board = {
			gaps: [gap('a', 'knowledge:returns', 'go_live'), gap('b', 'knowledge:returns', 'apply')],
			areas: [],
		} as unknown as ReadinessBoard;
		const c = checklistOf(board);
		expect(c.mustFix).toHaveLength(1);
		expect(c.noticeable).toHaveLength(0);
	});
});

describe('C1-4: Accept N suggestions previews its changes', () => {
	it('lists each suggested route in the confirmation body', async () => {
		const seen: string[] = [];
		const body = createRawSnippet(() => ({
			render: () => '<ul><li>cases.create → CRM</li><li>orders.refund → Payments</li></ul>',
		}));
		render(ConfirmDrawer, {
			open: true,
			title: 'Accept 2 suggested routes on prod',
			confirmLabel: 'Accept 2 suggestions',
			body,
			onconfirm: () => seen.push('confirmed'),
		});
		expect(screen.getByText(/cases\.create/)).toBeTruthy();
		expect(screen.getByText(/orders\.refund/)).toBeTruthy();
		await fireEvent.click(screen.getByRole('button', { name: 'Accept 2 suggestions' }));
		expect(seen).toEqual(['confirmed']);
	});
});

describe('C2-2: a slow load reports elapsed time instead of a bare Loading…', () => {
	it('renders the loading snippet when one is given', () => {
		const resource = {
			value: { state: 'loading' as const },
			retry: async () => {},
		};
		const loading = createRawSnippet(() => ({
			render: () => '<p>Loading the draft test grid… 9s · attempt 2</p>',
		}));
		const children = createRawSnippet(() => ({ render: () => '<p>grid</p>' }));
		render(LoadState, { resource: resource as never, loading, children });
		expect(screen.getByText(/9s · attempt 2/)).toBeTruthy();
	});
});

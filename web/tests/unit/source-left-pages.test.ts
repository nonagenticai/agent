// Crawl and sitemap sources: what strata_ingest held back or kept is told in plain words, a knowledge manager removes
// exactly the pages picked, and a website can carry a login with a marker text.
import { cleanup, fireEvent, render, screen, within } from '@testing-library/svelte';
import { tick } from 'svelte';
import { afterEach, describe, expect, it, vi } from 'vitest';

const api = vi.hoisted(() => ({ sourceRun: vi.fn(), removeSourcePages: vi.fn(), jobLanguages: vi.fn() }));
vi.mock('$lib/app.svelte', () => ({
	api: () => api,
	guard: async (action: () => Promise<unknown>) => {
		try {
			await action();
			return true;
		} catch {
			return false;
		}
	},
}));

import RunDetail from '../../src/routes/admin/jobs/[job]/sources/RunDetail.svelte';
import SourceEditor from '../../src/routes/admin/jobs/[job]/sources/SourceEditor.svelte';
import type { LeftPage, Source, SourceRun, SourceRunDetail } from '../../src/lib/api/types/tenant';
import {
	authOf,
	draftErrors,
	draftOf,
	inputOf,
	leftNotices,
	leftSummary,
	removedToast,
} from '../../src/lib/tenant/sources';

const run = (over: Partial<SourceRun> = {}): SourceRun => ({
	id: 'run-1',
	source_id: 'src-1',
	status: 'completed',
	started_at: '2026-12-30T10:00:00Z',
	finished_at: '2026-12-30T10:05:00Z',
	started_by: 'u-1',
	documents: 4,
	pages: { total: 1, by_status: { completed: 1 }, held: { known: 4, to_remove: 3 } },
	error: null,
	ingest_job_ids: [],
	mapping: null,
	uploads: null,
	replace_report: { deleted: 0, already_gone: 0, kept_shared: 0, failed: [] },
	...over,
});
const page = (id: string, over: Partial<LeftPage> = {}): LeftPage => ({
	id,
	title: `Page ${id}`,
	source: `https://help.example.nl/${id}`,
	added_at: '2026-12-01T10:00:00Z',
	why: 'held',
	store: null,
	removable: true,
	...over,
});
const detail = (left: LeftPage[], over: Partial<SourceRun> = {}): SourceRunDetail => ({
	run: run(over),
	ingest_jobs: [],
	documents: [],
	left_pages: left,
	left_blocked: null,
});
const settle = async () => {
	for (let i = 0; i < 4; i++) {
		await tick();
		await new Promise((r) => setTimeout(r, 0));
	}
};
const show = async (canWrite: boolean, onchange = vi.fn()) => {
	render(RunDetail, { sourceId: 'src-1', runId: 'run-1', canWrite, onchange });
	await settle();
	return onchange;
};

afterEach(() => {
	cleanup();
	vi.clearAllMocks();
});

describe('left pages of a run', () => {
	it('says a large removal was held and removes only the pages picked, after a confirmation', async () => {
		api.sourceRun.mockResolvedValue(detail([page('b'), page('c'), page('d')]));
		api.removeSourcePages.mockResolvedValue({ deleted: 2, already_gone: 0, kept_shared: 0, failed: [] });
		const onchange = await show(true);
		const box = within(screen.getByTestId('left-pages'));
		expect(box.getByText('Removals waiting for your approval')).toBeTruthy();
		expect(box.getByText(/^3 of the 4 pages/)).toBeTruthy();
		await fireEvent.click(box.getByLabelText('Page b'));
		await fireEvent.click(box.getByLabelText('Page d'));
		await fireEvent.click(box.getByRole('button', { name: 'Remove 2 pages…' }));
		expect(api.removeSourcePages).not.toHaveBeenCalled();
		await fireEvent.click(box.getByRole('button', { name: 'Remove 2 pages' }));
		await settle();
		expect(api.removeSourcePages).toHaveBeenCalledExactlyOnceWith('src-1', 'run-1', ['b', 'd']);
		expect(onchange).toHaveBeenCalledOnce();
		expect(api.sourceRun).toHaveBeenCalledTimes(2);
	});

	it('is read only without the knowledge_manager role', async () => {
		api.sourceRun.mockResolvedValue(detail([page('b')]));
		await show(false);
		const box = within(screen.getByTestId('left-pages'));
		for (const c of box.getAllByRole('checkbox')) expect((c as HTMLInputElement).disabled).toBe(true);
		const b = box.getByRole('button', { name: 'Remove selected pages…' }) as HTMLButtonElement;
		expect(b.disabled).toBe(true);
		expect(b.title).not.toBe('');
	});

	it('shows no list when nothing is left', async () => {
		api.sourceRun.mockResolvedValue(
			detail([], {
				pages: { total: 1, by_status: {} },
				replace_report: { deleted: 1, already_gone: 0, kept_shared: 0, failed: [] },
			}),
		);
		await show(true);
		expect(screen.queryByTestId('left-pages')).toBeNull();
		expect(screen.getByTestId('removed-pages').textContent).toContain('1 page removed');
	});

	it('shows the pages without a remove action, and why, when ingest takes no removal', async () => {
		const stuck = page('b', { why: 'not_delivered', removable: false });
		api.sourceRun.mockResolvedValue({ ...detail([stuck]), left_blocked: 'unavailable' });
		await show(true);
		const box = within(screen.getByTestId('left-pages'));
		expect(box.getByText('Page b')).toBeTruthy();
		expect(box.getByText('Pages cannot be removed right now')).toBeTruthy();
		expect(box.queryByRole('checkbox')).toBeNull();
		expect(box.queryByRole('button')).toBeNull();
	});

	it('sends a long selection in parts', async () => {
		const many = Array.from({ length: 1001 }, (_, i) => page(`p${i}`));
		api.sourceRun.mockResolvedValue(detail(many));
		api.removeSourcePages.mockResolvedValue({ deleted: 500, already_gone: 0, kept_shared: 0, failed: [] });
		await show(true);
		const box = within(screen.getByTestId('left-pages'));
		await fireEvent.click(box.getByLabelText('Select all'));
		await fireEvent.click(box.getByText('Remove 1001 pages…'));
		await fireEvent.click(box.getByText('Remove 1001 pages'));
		await settle();
		expect(api.removeSourcePages.mock.calls.map((c) => c[2].length)).toEqual([500, 500, 1]);
	});

	it('words why pages wait, and the outcome', () => {
		const base = { total: 1, by_status: {} };
		expect(leftNotices(null, [])).toEqual([]);
		expect(leftSummary(run({ pages: base }))).toBe('');
		const capped = leftNotices(
			{ ...base, complete: false },
			[page('a', { why: 'not_delivered' })],
			'unavailable',
		);
		expect(capped[1]!.text).toContain('not have been looked at');
		const titles = leftNotices(base, [
			page('a', { why: 'untracked' }),
			page('b', { why: 'other_store', store: 'Old' }),
			page('c', { why: 'other_store', store: 'Old' }),
			page('d', { why: 'earlier_crawl' }),
		]).map((x) => x.title);
		expect(titles).toEqual([
			'1 page from before pages were tracked',
			'1 page from an earlier crawl',
			'2 pages in the previous store',
		]);
		const report = { deleted: 0, already_gone: 0, kept_shared: 0, failed: [], to_review: 2 };
		expect(leftSummary(run({ pages: null, replace_report: report }))).toBe('2 pages to review');
		expect(leftSummary(run())).toBe('Removals waiting for approval');
		expect(removedToast({ deleted: 1, already_gone: 0, kept_shared: 1, failed: ['x'] })).toBe(
			'1 page removed. 1 kept: another source or an upload uses the same text. 1 could not be removed; try again.',
		);
	});
});

const website = (over: Partial<Source> = {}): Source => ({
	id: 'src-1',
	job: 'support',
	name: 'Members',
	type: 'website',
	config: {
		mode: 'crawl',
		url: 'https://help.example.nl/',
		auth: { type: 'cookie', marker: 'Sign out' },
	},
	mapping: [],
	target_store_id: 'st-1',
	schedule: null,
	enabled: true,
	has_credentials: true,
	credentials_updated_at: '2026-12-01T10:00:00Z',
	created_at: '2026-12-01T10:00:00Z',
	last_run: null,
	language: 'nl',
	...over,
});

describe('a website behind a login', () => {
	it('reads and writes config.auth with its marker', () => {
		const d = draftOf(website());
		expect([d.authType, d.marker]).toEqual(['cookie', 'Sign out']);
		expect(inputOf(d, true).config.auth).toEqual({ type: 'cookie', marker: 'Sign out' });
		expect(inputOf(d, true)).not.toHaveProperty('credentials');
		const off = inputOf({ ...d, authType: 'none' }, true);
		expect(off.config).not.toHaveProperty('auth');
		expect(off.credentials).toBeNull();
	});

	it('asks for the key, for one site, and for the key again when the kind of login changes', () => {
		const s = website();
		const d = draftOf(s);
		expect(draftErrors(d, s)).toEqual([]);
		expect(draftErrors({ ...d, clearSecret: true }, s)).toHaveLength(1);
		expect(draftErrors({ ...d, authType: 'bearer' }, s)).toHaveLength(1);
		expect(draftErrors({ ...d, authType: 'basic', secret: 'nocolon' }, s)[0]).toContain('name:password');
		const urls = 'https://help.example.nl/a\nhttps://shop.example.nl/b';
		expect(draftErrors({ ...d, mode: 'urls', urls }, s)[0]).toContain('same site');
	});

	it('drops a login the chosen type cannot use', () => {
		const d = { ...draftOf(null), type: 'api' as const, authType: 'cookie' as const };
		expect(authOf(d)).toBe('none');
		expect(inputOf(d, false).config.auth).toEqual({ type: 'none' });
	});

	it('explains the marker in the form', async () => {
		api.jobLanguages.mockResolvedValue({ draft: ['nl'] });
		render(SourceEditor, { source: website(), stores: [], targets: [], canWrite: true, onsaved: vi.fn() });
		await settle();
		const marker = screen.getByLabelText(/Text on signed-in pages/) as HTMLInputElement;
		expect(marker.value).toBe('Sign out');
		expect(document.getElementById('marker-hint')!.textContent).toContain('only when you are signed in');
	});
});

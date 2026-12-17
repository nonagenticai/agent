// The shared job selector on workspace pages with a job-dependent block: 0 jobs says "Choose an agent/job" with a
// link to Jobs (never an empty-job API call), 1 job names it, and many jobs let the reader switch the active job.
import { cleanup, fireEvent, render, screen } from '@testing-library/svelte';
import { afterEach, describe, expect, it } from 'vitest';
import JobScope from '../../src/lib/ui/JobScope.svelte';
import { app } from '../../src/lib/app.svelte';

const care = { key: 'care', label: 'Customer care' } as never;
const returns = { key: 'returns', label: 'Returns' } as never;

afterEach(() => {
	cleanup();
	app.jobs = [];
	app.job = '';
});

describe('JobScope', () => {
	it('0 jobs: shows Choose an agent/job and links to Jobs', () => {
		render(JobScope);
		expect(screen.getByTestId('job-scope-empty').textContent).toContain('Choose an agent/job');
		expect(screen.getByRole('link', { name: 'Open Jobs' }).getAttribute('href')).toBe('/admin/jobs');
		expect(screen.queryByTestId('job-scope-picker')).toBeNull();
	});

	it('1 job: names the active job without a picker', () => {
		app.jobs = [care];
		app.job = 'care';
		render(JobScope);
		expect(screen.getByTestId('job-scope-active').textContent).toContain('Customer care');
		expect(screen.queryByTestId('job-scope-picker')).toBeNull();
	});

	it('multiple jobs: shows the active job and switches it', async () => {
		app.jobs = [care, returns];
		app.job = 'care';
		render(JobScope);
		const input = screen.getByTestId('job-scope-picker') as HTMLInputElement;
		expect(input.value).toBe('Customer care');
		await fireEvent.focus(input);
		await fireEvent.input(input, { target: { value: 'Returns' } });
		await fireEvent.mouseDown(screen.getByRole('option'));
		expect(app.job).toBe('returns');
	});
});

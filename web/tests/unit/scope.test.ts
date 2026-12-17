// Workspace job context: guarded job links, the job-scope selector rule and the sidebar switcher value for 0, 1 and
// many jobs. Workspace pages whose job-dependent blocks read app.job must never call `/api/jobs//…` or link to
// `/admin/jobs//sources`, and the sidebar must show the active job where the page acts in one.
import { describe, expect, it } from 'vitest';
import {
	ALL_JOBS,
	JOBS_HREF,
	hasJobContext,
	jobHref,
	jobPath,
	jobScope,
	scopeSwitcherValue,
} from '../../src/lib/scope';

const job = (key: string, label: string) => ({ key, label });

describe('jobHref: guarded job-scoped links', () => {
	it('0 jobs: no active job falls back to the Jobs list, never /admin/jobs//…', () => {
		expect(jobHref('', '/sources')).toBe(JOBS_HREF);
		expect(jobHref('', '/knowledge-kinds')).toBe(JOBS_HREF);
		expect(jobHref('')).toBe(JOBS_HREF);
		expect(jobHref('', '/sources')).not.toContain('/admin/jobs//');
	});

	it('1 job: links into that job and encodes its key', () => {
		expect(jobHref('customer_care_agent', '/sources')).toBe('/admin/jobs/customer_care_agent/sources');
		expect(jobHref('a b', '/operations')).toBe('/admin/jobs/a%20b/operations');
		expect(jobHref('customer_care_agent')).toBe(jobPath('customer_care_agent'));
	});

	it('multiple jobs: the passed active job wins, not another job', () => {
		const jobs = [job('care', 'Customer care'), job('returns', 'Returns')];
		expect(jobHref(jobs[1]!.key, '/knowledge-kinds')).toBe('/admin/jobs/returns/knowledge-kinds');
		expect(jobHref(jobs[0]!.key, '/sources')).toBe('/admin/jobs/care/sources');
	});
});

describe('jobScope: selector state for job-dependent workspace blocks', () => {
	it('0 jobs is the explicit empty state', () => {
		expect(jobScope([], '')).toEqual({ empty: true, value: '', label: '', options: [] });
		expect(jobScope([], 'stale')).toEqual({ empty: true, value: '', label: '', options: [] });
	});

	it('1 job selects it, even when the remembered key is empty or stale', () => {
		const jobs = [job('care', 'Customer care')];
		expect(jobScope(jobs, 'care')).toEqual({
			empty: false,
			value: 'care',
			label: 'Customer care',
			options: ['care'],
		});
		expect(jobScope(jobs, '').value).toBe('care');
		expect(jobScope(jobs, 'gone').value).toBe('care');
	});

	it('multiple jobs keep the active one and fall back to the first only when it is unknown', () => {
		const jobs = [job('care', 'Customer care'), job('returns', 'Returns'), job('billing', 'Billing')];
		const picked = jobScope(jobs, 'returns');
		expect(picked.empty).toBe(false);
		expect(picked.value).toBe('returns');
		expect(picked.label).toBe('Returns');
		expect(picked.options).toEqual(['care', 'returns', 'billing']);
		expect(jobScope(jobs, '').value).toBe('care');
		expect(jobScope(jobs, 'gone').label).toBe('Customer care');
	});
});

describe('scopeSwitcherValue: sidebar never says "All jobs" inside Agent scope', () => {
	it('workspace routes use the all-jobs option regardless of job count', () => {
		expect(scopeSwitcherValue(false, '', [])).toBe(ALL_JOBS);
		expect(scopeSwitcherValue(false, 'care', [job('care', 'Customer care')])).toBe(ALL_JOBS);
		expect(
			scopeSwitcherValue(false, 'returns', [job('care', 'Customer care'), job('returns', 'Returns')]),
		).toBe(ALL_JOBS);
	});

	it('agent scope with 0 jobs has only the all-jobs option (the switcher is hidden)', () => {
		expect(scopeSwitcherValue(true, '', [])).toBe(ALL_JOBS);
	});

	it('agent scope with 1 job shows it', () => {
		const jobs = [job('care', 'Customer care')];
		expect(scopeSwitcherValue(true, 'care', jobs)).toBe('care');
		expect(scopeSwitcherValue(true, '', jobs)).toBe('care');
	});

	it('agent scope with multiple jobs shows the active job, never the all-jobs option', () => {
		const jobs = [job('care', 'Customer care'), job('returns', 'Returns')];
		expect(scopeSwitcherValue(true, 'returns', jobs)).toBe('returns');
		expect(scopeSwitcherValue(true, 'gone', jobs)).toBe('care');
		expect(scopeSwitcherValue(true, 'returns', jobs)).not.toBe(ALL_JOBS);
	});
});

describe('hasJobContext: workspace routes with hidden app.job blocks', () => {
	it('marks the listed job-dependent workspace routes (and their detail routes)', () => {
		expect(hasJobContext('/admin/knowledge/stores')).toBe(true);
		expect(hasJobContext('/admin/knowledge/jobs')).toBe(true);
		expect(hasJobContext('/admin/knowledge/platform')).toBe(true);
		expect(hasJobContext('/admin/connections/systems')).toBe(true);
		expect(hasJobContext('/admin/connections/systems/shopify-prod')).toBe(true);
	});

	it('leaves tenant-wide and job pages to their own scope', () => {
		expect(hasJobContext('/admin')).toBe(false);
		expect(hasJobContext('/admin/users')).toBe(false);
		expect(hasJobContext('/admin/knowledge/eval')).toBe(false);
		expect(hasJobContext('/admin/jobs/[job]')).toBe(false);
		expect(hasJobContext(null)).toBe(false);
	});
});

/**
 * Job-scoped admin URLs. Job pages live under `/admin/jobs/{job}/…`; the tenant pages (audit, providers, users,
 * knowledge stores, ingest jobs, connections, …) stay at `/admin/…`. The page registry is `$lib/pages`.
 */

const JOB_ROUTE_ID = '/admin/jobs/[job]';

/** The Jobs list: the destination when a workspace page has no active job to act in. */
export const JOBS_HREF = '/admin/jobs';

/** The extra value of the sidebar job switcher: the workspace's tenant-wide choice (not one job). */
export const ALL_JOBS = '__all__';

export interface JobChoice {
	key: string;
	label: string;
}

/**
 * Workspace routes whose job-dependent blocks act in `app.job` (T7 stores coverage + search preview, T8 Sources
 * links, T9 Knowledge kinds link, T10 Systems job fit). Their sidebar switcher shows the active job instead of
 * claiming the tenant-wide "All agents" choice while the page is reading one job.
 */
const JOB_CONTEXT_ROUTES: readonly string[] = [
	'/admin/knowledge/stores',
	'/admin/knowledge/jobs',
	'/admin/knowledge/platform',
	'/admin/connections/systems',
];

/** The admin URL of `sub` (a job sub-path such as `/release`, optionally with more path or a query) in `job`. */
export function jobPath(job: string, sub = ''): string {
	return `/admin/jobs/${encodeURIComponent(job)}${sub}`;
}

/** The admin URL of `sub` in `job`, or the Jobs list when there is no active job (0-job tenant). */
export function jobHref(job: string, sub = ''): string {
	return job ? jobPath(job, sub) : JOBS_HREF;
}

/** The job a route acts in, when it is a job page (`/admin/jobs/[job]/…`); else null. */
export function routeJob(routeId: string | null, params: Record<string, string | undefined>): string | null {
	if (!routeId || !(routeId === JOB_ROUTE_ID || routeId.startsWith(`${JOB_ROUTE_ID}/`))) return null;
	return params.job || null;
}

/** The same page in another job (`/admin/jobs/a/ontology` → `/admin/jobs/b/ontology`); null off job pages. */
export function switchJobPath(pathname: string, job: string): string | null {
	const m = /^\/admin\/jobs\/[^/]+(\/.*)?$/.exec(pathname);
	if (!m) return null;
	return jobPath(job, m[1] ?? '');
}

/** True when a workspace route has a job-dependent block that reads `app.job` and must show the active job. */
export function hasJobContext(routeId: string | null): boolean {
	if (!routeId) return false;
	return JOB_CONTEXT_ROUTES.some((r) => routeId === r || routeId.startsWith(`${r}/`));
}

export interface JobScope {
	/** True when the tenant has no job at all: job-dependent blocks show a choose-an-agent/job state. */
	empty: boolean;
	/** The active job key, or '' when the tenant has no job. */
	value: string;
	/** The active job's label, or '' when the tenant has no job. */
	label: string;
	/** Every job key the tenant has, in order. */
	options: string[];
}

/**
 * The job a workspace page's job-dependent block acts in: `current` when the tenant still has it, else its first
 * job, else empty. One rule for the selector, the guarded links and their tests (0, 1 and many jobs).
 */
export function jobScope(jobs: readonly JobChoice[], current: string): JobScope {
	const options = jobs.map((j) => j.key);
	if (!jobs.length) return { empty: true, value: '', label: '', options: [] };
	const active = jobs.find((j) => j.key === current) ?? jobs[0]!;
	return { empty: false, value: active.key, label: active.label, options };
}

/**
 * The sidebar switcher's selected value: inside Agent scope (or a job-context workspace route) it is the active
 * job, never the tenant-wide "All agents" option; on other workspace routes it is the all-jobs option. A tenant
 * with no jobs only has the all-jobs option (the switcher itself is hidden while `app.jobs` is empty).
 */
export function scopeSwitcherValue(inAgent: boolean, current: string, jobs: readonly JobChoice[]): string {
	if (!inAgent || !jobs.length) return ALL_JOBS;
	return jobScope(jobs, current).value;
}

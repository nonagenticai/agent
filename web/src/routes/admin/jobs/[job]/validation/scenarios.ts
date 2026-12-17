// J17 evaluation-asset helpers (pure, no world access): which compiled scenario the job itself added, links from
// a failing cell, and the activity choices of the job's journey for the question form. Unit tested in
// tests/unit/validation-assets.test.ts.
import type { JobJourneyActivity, TestScenario } from '$lib/api/types/journey';

export interface ActivityChoice {
	key: string;
	label: string;
}

/**
 * The card id of a scenario this job added (`chat-<n>`, compiled as `<activity>/<chat-n>`), or null for a platform
 * scenario. Platform scenarios are the pinned use-case card's (`s1`, …) and are never editable here; the API
 * refuses a platform id with 404 `scenario_not_found`.
 */
export function tenantScenarioId(s: Pick<TestScenario, 'id' | 'activity'>): string | null {
	const prefix = `${s.activity}/`;
	if (!s.id.startsWith(prefix)) return null;
	const id = s.id.slice(prefix.length);
	return /^chat-\d+$/.test(id) ? id : null;
}

/** `/chat` URL that opens the test chat for this job in env=test, optionally prefilled with a phrasing. */
export function testChatHref(job: string, phrasing?: string): string {
	const q = new URLSearchParams({ job, env: 'test' });
	if (phrasing && phrasing.trim()) q.set('q', phrasing);
	return `/chat?${q.toString()}`;
}

/** The job journey activities offered as suggestions in the question form (key + label). Free text stays allowed. */
export function activityChoices(activities: Pick<JobJourneyActivity, 'key' | 'label'>[]): ActivityChoice[] {
	return activities.map((a) => ({ key: a.key, label: a.label }));
}

/** The default activity of a new validation question: the first activity the job has not hidden. */
export function defaultActivityKey(activities: Pick<JobJourneyActivity, 'key' | 'refinement'>[]): string {
	return activities.find((a) => a.refinement !== 'hidden')?.key ?? activities[0]?.key ?? '';
}

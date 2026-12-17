// J17 evaluation assets (F-55): tenant-added scenario identity, test-chat links and activity choices.
import { describe, expect, it } from 'vitest';
import type { JobJourneyActivity } from '../../src/lib/api/types/journey';
import {
	activityChoices,
	defaultActivityKey,
	testChatHref,
	tenantScenarioId,
} from '../../src/routes/admin/jobs/[job]/validation/scenarios';

describe('evaluation-asset helpers', () => {
	it('recognises only the job’s own chat-<n> scenarios, never platform ones', () => {
		expect(
			tenantScenarioId({
				activity: 'orientation:ask_policy_question',
				id: 'orientation:ask_policy_question/chat-12',
			}),
		).toBe('chat-12');
		expect(tenantScenarioId({ activity: 'a:b', id: 'a:b/s1' })).toBeNull();
		expect(tenantScenarioId({ activity: 'a:b', id: 'a:c/chat-1' })).toBeNull();
		expect(tenantScenarioId({ activity: 'a:b', id: 'a:b/chat-x' })).toBeNull();
	});
	it('builds the /chat test link with job, env=test and optional phrasing', () => {
		expect(testChatHref('job-1')).toBe('/chat?job=job-1&env=test');
		expect(testChatHref('job 1', 'where is my parcel?')).toBe(
			'/chat?job=job+1&env=test&q=where+is+my+parcel%3F',
		);
		expect(testChatHref('job-1', '   ')).toBe('/chat?job=job-1&env=test');
	});
	it('offers the journey activities and defaults to the first non-hidden one', () => {
		const acts: Pick<JobJourneyActivity, 'key' | 'label' | 'refinement'>[] = [
			{ key: 'a:hidden', label: 'Hidden', refinement: 'hidden' },
			{ key: 'a:first', label: 'First', refinement: 'base' },
			{ key: 'a:own', label: 'Own', refinement: 'extension' },
		];
		expect(activityChoices(acts)).toEqual([
			{ key: 'a:hidden', label: 'Hidden' },
			{ key: 'a:first', label: 'First' },
			{ key: 'a:own', label: 'Own' },
		]);
		expect(defaultActivityKey(acts)).toBe('a:first');
		expect(defaultActivityKey([])).toBe('');
		const onlyHidden: Pick<JobJourneyActivity, 'key' | 'refinement'>[] = [
			{ key: 'a:only', refinement: 'hidden' },
		];
		expect(defaultActivityKey(onlyHidden)).toBe('a:only');
	});
});

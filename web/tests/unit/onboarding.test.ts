// F-05: the onboarding questionnaire's summary is the card's early data-readiness flag, and "complete" requires every
// question to carry an answer. Pure functions; the page renders them.
import { describe, expect, it } from 'vitest';
import {
	ONBOARDING_GROUPS,
	isAnswered,
	summariseOnboarding,
	type OnboardingAnswers,
	type OnboardingStatus,
} from '$lib/tenant/onboarding';

const dataGroup = ONBOARDING_GROUPS.find((g) => g.key === 'data')!;

function dataAnswers(status: (i: number) => OnboardingStatus): OnboardingAnswers {
	return {
		data: Object.fromEntries(dataGroup.questions.map((q, i) => [q.key, { status: status(i) }])),
	};
}

describe('the onboarding capability questionnaire', () => {
	it('flags data readiness until every data answer is ready', () => {
		const empty = summariseOnboarding({});
		expect(empty.total).toBe(dataGroup.questions.length);
		expect(empty.answered).toBe(0);
		expect(empty.flagged).toBe(true);

		const partial = summariseOnboarding(dataAnswers((i) => (i === 0 ? 'partial' : 'ready')));
		expect(partial.answered).toBe(dataGroup.questions.length);
		expect(partial.ready).toBe(dataGroup.questions.length - 1);
		expect(partial.flagged).toBe(true);

		const allReady = summariseOnboarding(dataAnswers(() => 'ready'));
		expect(allReady.flagged).toBe(false);
	});

	it('is complete only when every group and question carries a status', () => {
		const full: OnboardingAnswers = Object.fromEntries(
			ONBOARDING_GROUPS.map((g) => [
				g.key,
				Object.fromEntries(g.questions.map((q) => [q.key, { status: 'ready' as const }])),
			]),
		);
		expect(isAnswered(full)).toBe(true);

		const lastGroup = ONBOARDING_GROUPS.at(-1)!;
		const lastQuestion = lastGroup.questions.at(-1)!;
		delete full[lastGroup.key]![lastQuestion.key];
		expect(isAnswered(full)).toBe(false);
	});
});

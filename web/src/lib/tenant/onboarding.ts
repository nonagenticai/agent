// F-05: the tenant onboarding capability questionnaire. Four groups — data, process, organisation, technology — the
// workspace home asks once, until the tenant marks it complete. The data group is the early readiness flag: a
// "partial" or "missing" answer there means the agent cannot resolve a customer from the platform's own data yet.
// Answers are stored verbatim under `group -> question -> {status, note?}`.
export type OnboardingStatus = 'ready' | 'partial' | 'missing';

export interface OnboardingQuestion {
	key: string;
	label: string;
	hint?: string;
}

export interface OnboardingGroup {
	key: 'data' | 'process' | 'organisation' | 'technology';
	label: string;
	questions: OnboardingQuestion[];
}

export type OnboardingAnswers = Record<string, Record<string, { status?: OnboardingStatus; note?: string }>>;

export const ONBOARDING_GROUPS: OnboardingGroup[] = [
	{
		key: 'data',
		label: 'Data',
		questions: [
			{
				key: 'customer_api',
				label: 'Customer, order and delivery data are reachable through an API',
				hint: 'The agent resolves “my order” from this data, never by asking the customer.',
			},
			{
				key: 'knowledge_current',
				label: 'Product and policy documents are current',
				hint: 'Returns, shipping, warranty and similar policies the agent may quote.',
			},
			{
				key: 'data_complete',
				label: 'Records are complete enough to answer without asking for an id',
			},
		],
	},
	{
		key: 'process',
		label: 'Process',
		questions: [
			{ key: 'procedures', label: 'Support procedures are written down' },
			{ key: 'escalation', label: 'Handover and escalation rules are agreed' },
			{ key: 'owner', label: 'A named person owns each agent' },
		],
	},
	{
		key: 'organisation',
		label: 'Organisation',
		questions: [
			{ key: 'staff', label: 'Support staff can take a handover' },
			{ key: 'roles', label: 'Roles and permissions are decided' },
			{ key: 'release_approver', label: 'Someone can approve a release' },
		],
	},
	{
		key: 'technology',
		label: 'Technology',
		questions: [
			{ key: 'systems', label: 'Systems have an API or a connector template' },
			{ key: 'credentials', label: 'Credentials can be issued for those systems' },
			{ key: 'environments', label: 'There is a test environment to try the agent in' },
		],
	},
];

export const STATUS_LABEL: Record<OnboardingStatus, string> = {
	ready: 'Ready',
	partial: 'Partly',
	missing: 'Not yet',
};

/** The early data-readiness flag: how many data questions are ready, and whether any is not. */
export function summariseOnboarding(answers: OnboardingAnswers) {
	const data = answers.data ?? {};
	const questions = ONBOARDING_GROUPS[0]?.questions ?? [];
	const answered = questions.filter((q) => data[q.key]?.status).length;
	const ready = questions.filter((q) => data[q.key]?.status === 'ready').length;
	const flagged = questions.some((q) => (data[q.key]?.status ?? 'missing') !== 'ready');
	return { answered, ready, total: questions.length, flagged };
}

/** Every group answered (any status) — what "complete" requires. */
export function isAnswered(answers: OnboardingAnswers): boolean {
	return ONBOARDING_GROUPS.every((g) => g.questions.every((q) => !!answers[g.key]?.[q.key]?.status));
}

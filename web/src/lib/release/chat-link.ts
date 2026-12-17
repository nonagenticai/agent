// Deep links into the staff Test chat (L2): carry the job and environment so a link from a job page, the draft
// bar or a validation failure always tests the right job's design with the right phrasing.
// `env` is `test` (Draft) or `live` (Production); the chat page maps `live` to its `prod` conversation env.

export type ChatLinkEnv = 'test' | 'live';

export function chatHref(job: string, opts: { env?: ChatLinkEnv; q?: string | null } = {}): string {
	const p = new URLSearchParams();
	if (job) p.set('job', job);
	p.set('env', opts.env ?? 'test');
	const q = opts.q?.trim();
	if (q) p.set('q', q);
	return `/chat?${p.toString()}`;
}

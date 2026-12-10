/** What a conversation pane prints when the frame feed it was given ends in error.
 *
 * The pane never opens a stream of its own: a caller hands it frames. When that feed throws, the transcript
 * it has shown so far is all the reader will ever see from it, so the pane must say so — a pane that keeps
 * looking live while nothing arrives is how a staff member answers a question the customer already rephrased.
 */
export function feedStopped(e: unknown): string {
	const why = e instanceof Error && e.message ? `: ${e.message}` : '';
	return `The live feed stopped${why}. Reopen the conversation to resync.`;
}

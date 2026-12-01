// Retry pacing for the support event stream: exponential, capped and jittered. A stream that keeps failing must not
// hammer the edge on a fixed 10 s cadence (ERR_HTTP2_PROTOCOL_ERROR, live audit 2026-12-01). The poll stays the data
// path; this only paces the reconnects. `rand` is injectable so the curve is unit-tested.

export interface Backoff {
	/** The delay before a first retry (attempt 0). */
	baseMs?: number;
	/** The longest delay this backoff ever returns. */
	capMs?: number;
}

/**
 * Delay before retry `attempt` (0-based): `min(cap, base · 2^attempt)` scaled to 50–100 % of that step, so a fleet
 * of clients does not reconnect in lockstep. Never exceeds `cap`.
 */
export function backoffDelay(attempt: number, opts: Backoff = {}, rand: () => number = Math.random): number {
	const base = Math.max(1, opts.baseMs ?? 1_000);
	const cap = Math.max(base, opts.capMs ?? 30_000);
	const n = Number.isFinite(attempt) ? Math.max(0, Math.floor(attempt)) : 0;
	const step = Math.min(cap, base * 2 ** n);
	const r = rand();
	const jitter = Number.isFinite(r) ? Math.max(0, Math.min(1, r)) : 1;
	return Math.round(Math.min(cap, step / 2 + jitter * (step / 2)));
}

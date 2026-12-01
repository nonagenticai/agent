// Pure readers over a transcript and a case timeline, shared by the case page and the operator console:
// - `customerTurns`: the "turns" figure beside a transcript, counted from the transcript itself so it cannot read
//   "0 turns" over visible messages (CS-101, live audit 2026-12-01). A turn is a customer message.
// - `typedHandoverReason`: the customer's own words on a handover (their latest message — what they typed when they
//   asked for a person), so the console's needs card can show the reason instead of only the reason code.
// Unit-tested in tests/unit/support-transcript.test.ts.

/** The shape both a transcript row (MessageView.kind / TranscriptMessage.role) and a read model can satisfy. */
export interface TypedLine {
	kind?: string;
	role?: string;
}

/** Turns as the customer experiences them: their own messages in the transcript. */
export function customerTurns(messages: readonly TypedLine[]): number {
	return messages.filter((m) => (m.kind ?? m.role) === 'customer').length;
}

/** The one timeline line the reason reader needs (TimelineEvent's `message` variant). */
export interface CustomerLine {
	kind: string;
	from?: string;
	text?: string;
}

/** The handover reason the customer typed: their latest message in the timeline, or null when none. */
export function typedHandoverReason(events: readonly CustomerLine[]): string | null {
	for (const e of [...events].reverse()) {
		if (e.kind === 'message' && e.from === 'customer') {
			const t = e.text?.trim();
			if (t) return t;
		}
	}
	return null;
}

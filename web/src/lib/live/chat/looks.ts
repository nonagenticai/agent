// Chat line + outbox model for the test chat (Telegram look). The outbox statuses are the fixture chat's: `sending` (POST open), `queued` (202 accepted,
// reply on its way), `failed` (refused; retry is safe), `unknown` (kept for the shells, unused by the fixture).
import type { ChatEvent } from '$lib/api/types/live';

export type PendingStatus = 'queued' | 'sending' | 'unknown' | 'failed';
export interface Pending {
	id: string;
	text: string;
	status: PendingStatus;
}

/** "Anna de Vries" -> "AV", "agent" -> "AG", "" -> "?" */
export function initials(name: string): string {
	const parts = name
		.trim()
		.split(/[\s._-]+/)
		.filter(Boolean);
	if (parts.length === 0) return '?';
	if (parts.length === 1) return parts[0]!.slice(0, 2).toUpperCase();
	return (parts[0]![0]! + parts.at(-1)![0]!).toUpperCase();
}

/** A message's clock time ("2:37 PM" in en-US, "14:37" in a 24-hour locale); '' for a message not yet stored. */
export function formatTime(ms: number | null, locale?: string, timeZone?: string): string {
	if (ms === null || !Number.isFinite(ms)) return '';
	return new Intl.DateTimeFormat(locale, { hour: 'numeric', minute: '2-digit', timeZone }).format(ms);
}

/**
 * A stored customer message is `sent`, and `read` once an agent message follows it; an unsent one carries its
 * outbox status. Agent and system lines are `sent`.
 */
export type LineStatus = 'sent' | 'read' | PendingStatus;
export interface ChatLine {
	key: string;
	role: ChatEvent['role'];
	text: string;
	/** Server time; null while the message is still in the outbox. */
	at: number | null;
	status: LineStatus;
}

/** The server log followed by the outbox's pending bubbles, in the order the customer sees them. */
export function chatLines(chat: ChatEvent[], pending: Pending[]): ChatLine[] {
	const visible = chat.filter((m) => m.kind !== 'surface');
	let lastAgent = -1;
	visible.forEach((m, i) => {
		if (m.role === 'agent') lastAgent = i;
	});
	const stored: ChatLine[] = visible.map((m, i) => ({
		key: `${m.conversation_id}|${m.message_id}|${m.role}`,
		role: m.role,
		text: m.text,
		at: m.at_ms,
		status: m.role === 'customer' && i < lastAgent ? 'read' : 'sent',
	}));
	return [
		...stored,
		...pending.map((p) => ({
			key: `pending|${p.id}`,
			role: 'customer' as const,
			text: p.text,
			at: null,
			status: p.status,
		})),
	];
}

/** Short words for an unsent message's state, shown beside it in every look. */
export const PENDING_LABEL: Record<PendingStatus, string> = {
	queued: 'accepted · reply on its way',
	sending: 'sending',
	unknown: 'outcome unknown',
	failed: 'not sent',
};

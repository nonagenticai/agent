// CS-101 / D-2 (live audit 2026-12-01): the "turns" figure beside a transcript counts the customer's messages in
// the transcript itself (never "0 turns" over visible messages), and the console's needs card reads the reason the
// customer typed from their latest message.
import { describe, expect, it } from 'vitest';
import { customerTurns, typedHandoverReason } from '$lib/support/transcript';

describe('customerTurns', () => {
	it('counts only the customer messages of a transcript', () => {
		const messages = [
			{ kind: 'customer' },
			{ kind: 'agent' },
			{ kind: 'customer' },
			{ kind: 'staff' },
			{ kind: 'system' },
			{ kind: 'note' },
		];
		expect(customerTurns(messages)).toBe(2);
	});

	it('reads the role of a transcript line as well', () => {
		expect(customerTurns([{ role: 'customer' }, { role: 'agent' }])).toBe(1);
	});

	it('is zero for an empty transcript', () => {
		expect(customerTurns([])).toBe(0);
	});
});

describe('typedHandoverReason', () => {
	const message = (from: 'customer' | 'staff', text: string) => ({ kind: 'message', from, text }) as const;

	it('returns the latest customer message', () => {
		expect(typedHandoverReason([message('customer', 'Can I speak to a person?')])).toBe(
			'Can I speak to a person?',
		);
	});

	it('skips staff lines, operations and blank text', () => {
		const events = [
			{ kind: 'operation' },
			message('customer', 'My parcel is late'),
			message('staff', 'One moment'),
			message('customer', '   '),
		];
		expect(typedHandoverReason(events)).toBe('My parcel is late');
	});

	it('is null when the customer never wrote', () => {
		expect(typedHandoverReason([{ kind: 'operation' }, message('staff', 'hello')])).toBeNull();
		expect(typedHandoverReason([])).toBeNull();
	});
});

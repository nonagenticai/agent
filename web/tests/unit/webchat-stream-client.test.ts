// The public webchat widget's conversation stream client (crates/agent-api/src/channels/webchat_stream_client.js):
// fetch-based SSE reconnect that honors 429 + Retry-After with bounded exponential backoff and stops on 401/403/404.
import { afterEach, describe, expect, it, vi } from 'vitest';

await import('../../../crates/agent-api/src/channels/webchat_stream_client.js');

type StreamEvent = { event: string; data: string; id: string };
type ParsedBlock = {
	event: string;
	data: string | null;
	id: string | null;
	retry: number | null;
	seen: boolean;
};
type DelayOpts = { minDelayMs?: number; maxDelayMs?: number; maxRetryAfterMs?: number };
type OpenOpts = {
	url: string | ((lastEventId: string) => string);
	fetch: (url: string, init: RequestInit) => Promise<unknown>;
	headers?: () => Record<string, string>;
	onEvent?: (ev: StreamEvent) => void;
	onFatal?: (status: number) => void;
	minDelayMs?: number;
	maxDelayMs?: number;
	maxRetryAfterMs?: number;
};
type StreamClient = {
	parseRetryAfter(value: string | null, nowMs?: number): number | null;
	reconnectDelay(attempt: number, retryAfterMs?: number | null, opts?: DelayOpts): number;
	parseSseBlock(block: string): ParsedBlock | null;
	open(opts: OpenOpts): { close(): void };
};
const SC = (globalThis as unknown as { NonAgenticWebchatStream: StreamClient }).NonAgenticWebchatStream;

function streamBody(text: string) {
	const encoder = new TextEncoder();
	const chunk = encoder.encode(text);
	let done = false;
	return {
		getReader() {
			return {
				read: async () => {
					if (done) return { done: true, value: undefined };
					done = true;
					return { done: false, value: chunk };
				},
				cancel: async () => {},
			};
		},
	};
}

function reply(status: number, headers: Record<string, string> = {}, text = '') {
	return {
		status,
		ok: status >= 200 && status < 300,
		headers: {
			get(name: string) {
				return headers[name.toLowerCase()] ?? null;
			},
		},
		body: text ? streamBody(text) : { cancel: async () => {} },
	};
}

async function tick() {
	await vi.advanceTimersByTimeAsync(0);
}

afterEach(() => {
	vi.useRealTimers();
});

describe('webchat stream client backoff', () => {
	it('parses delay-seconds and HTTP-date Retry-After values', () => {
		expect(SC.parseRetryAfter('5')).toBe(5000);
		expect(SC.parseRetryAfter(' 0 ')).toBe(0);
		expect(SC.parseRetryAfter('soon')).toBeNull();
		expect(SC.parseRetryAfter(null)).toBeNull();
		const now = Date.parse('2026-12-15T00:00:00Z');
		expect(SC.parseRetryAfter('Tue, 15 Dec 2026 00:00:07 GMT', now)).toBe(7000);
	});

	it('backs off exponentially to 30 s and honours Retry-After up to 60 s', () => {
		expect(SC.reconnectDelay(0)).toBe(1000);
		expect(SC.reconnectDelay(1)).toBe(2000);
		expect(SC.reconnectDelay(2)).toBe(4000);
		expect(SC.reconnectDelay(5)).toBe(30000);
		expect(SC.reconnectDelay(10)).toBe(30000);
		// Retry-After is a floor, not a tight loop
		expect(SC.reconnectDelay(0, 5000)).toBe(5000);
		expect(SC.reconnectDelay(4, 5000)).toBe(16000);
		// and is itself bounded
		expect(SC.reconnectDelay(0, 300000)).toBe(60000);
	});

	it('parses SSE blocks with event, data, id, retry and comments', () => {
		expect(SC.parseSseBlock(': connected')).toEqual({
			event: 'message',
			data: null,
			id: null,
			retry: null,
			seen: true,
		});
		expect(
			SC.parseSseBlock('event: sign_in\nid: 7\nretry: 2500\ndata: {"url":"https://shop.example"}'),
		).toEqual({
			event: 'sign_in',
			data: '{"url":"https://shop.example"}',
			id: '7',
			retry: 2500,
			seen: true,
		});
		expect(SC.parseSseBlock('data: a\ndata: b')).toMatchObject({ data: 'a\nb' });
		expect(SC.parseSseBlock('')).toBeNull();
	});
});

describe('webchat stream client reconnect loop', () => {
	it('honors 429 Retry-After and stops on 401/403/404 instead of tight-looping', async () => {
		vi.useFakeTimers();
		const calls: string[] = [];
		const responses = [reply(429, { 'retry-after': '5' }), reply(429, { 'retry-after': '5' }), reply(403)];
		const fetch = vi.fn(async (url: string) => {
			calls.push(url);
			return responses.shift();
		});
		const fatal = vi.fn();
		const handle = SC.open({
			url: 'https://chat.example/events',
			fetch,
			onEvent: vi.fn(),
			onFatal: fatal,
		});
		await tick();
		expect(calls).toHaveLength(1);
		await vi.advanceTimersByTimeAsync(4999);
		expect(calls).toHaveLength(1);
		await vi.advanceTimersByTimeAsync(1);
		expect(calls).toHaveLength(2);
		await vi.advanceTimersByTimeAsync(5000);
		expect(calls).toHaveLength(3);
		expect(fatal).toHaveBeenCalledWith(403);
		await vi.advanceTimersByTimeAsync(120000);
		expect(calls).toHaveLength(3);
		handle.close();
	});

	it('doubles the wait on repeated failures without Retry-After', async () => {
		vi.useFakeTimers();
		const at: number[] = [];
		const responses = [reply(429), reply(429), reply(429), reply(404)];
		const fetch = vi.fn(async () => {
			at.push(Date.now());
			return responses.shift();
		});
		const fatal = vi.fn();
		const handle = SC.open({
			url: 'https://chat.example/events',
			fetch,
			onEvent: vi.fn(),
			onFatal: fatal,
		});
		await tick();
		await vi.advanceTimersByTimeAsync(1000);
		await vi.advanceTimersByTimeAsync(2000);
		await vi.advanceTimersByTimeAsync(4000);
		expect(at).toHaveLength(4);
		const base = at[0]!;
		expect(at.map((t) => t - base)).toEqual([0, 1000, 3000, 7000]);
		expect(fatal).toHaveBeenCalledWith(404);
		handle.close();
	});

	it('delivers events, remembers the SSE id and sends it as last_event_id on reconnect', async () => {
		vi.useFakeTimers();
		const calls: string[] = [];
		const responses = [
			reply(
				200,
				{ 'content-type': 'text/event-stream' },
				': connected\n\n' +
					'event: sign_in\ndata: {"url":"https://shop.example/login"}\n\n' +
					'event: message\nid: msg/abc\ndata: {"id":"msg/abc","kind":"text","text":"hi"}\n\n',
			),
			reply(403),
		];
		const fetch = vi.fn(async (url: string) => {
			calls.push(url);
			return responses.shift();
		});
		const events: StreamEvent[] = [];
		const fatal = vi.fn();
		const handle = SC.open({
			url: (lastId: string) =>
				'https://chat.example/events' + (lastId ? '?last_event_id=' + encodeURIComponent(lastId) : ''),
			fetch,
			onEvent: (ev) => events.push(ev),
			onFatal: fatal,
		});
		await tick();
		expect(events).toEqual([
			{ event: 'sign_in', data: '{"url":"https://shop.example/login"}', id: '' },
			{ event: 'message', data: '{"id":"msg/abc","kind":"text","text":"hi"}', id: 'msg/abc' },
		]);
		// the stream ended cleanly; a reconnect goes out after the minimum backoff with the cursor
		await vi.advanceTimersByTimeAsync(1000);
		expect(calls).toHaveLength(2);
		expect(calls[1]).toBe('https://chat.example/events?last_event_id=msg%2Fabc');
		expect(fatal).toHaveBeenCalledWith(403);
		handle.close();
	});

	it('sends the caller headers, read again on every reconnect', async () => {
		vi.useFakeTimers();
		const sent: unknown[] = [];
		const responses = [reply(503), reply(403)];
		const fetch = vi.fn(async (_url: string, init: RequestInit) => {
			sent.push(init.headers);
			return responses.shift();
		});
		let token = 'one';
		const handle = SC.open({
			url: 'https://chat.example/events',
			headers: () => ({ 'x-webchat-token': token }),
			fetch,
		});
		await tick();
		token = 'two';
		await vi.advanceTimersByTimeAsync(1000);
		expect(sent).toEqual([
			{ 'x-webchat-token': 'one', accept: 'text/event-stream' },
			{ 'x-webchat-token': 'two', accept: 'text/event-stream' },
		]);
		handle.close();
	});

	it('stop() cancels a pending reconnect', async () => {
		vi.useFakeTimers();
		const fetch = vi.fn(async () => reply(429, { 'retry-after': '5' }));
		const handle = SC.open({
			url: 'https://chat.example/events',
			fetch,
			onEvent: vi.fn(),
		});
		await tick();
		expect(fetch).toHaveBeenCalledTimes(1);
		handle.close();
		await vi.advanceTimersByTimeAsync(60000);
		expect(fetch).toHaveBeenCalledTimes(1);
	});
});

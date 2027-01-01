// The public webchat widget's reload/resume fidelity: the stored history read restores citations, the staff
// author's display name, the CSAT prompt buttons and the stored A2UI surfaces, without showing duplicated turns.
// jsdom environment; the widget is a plain browser IIFE, executed per test against a fresh DOM.
import { readFileSync } from 'node:fs';
import { resolve } from 'node:path';
import { afterEach, describe, expect, it, vi } from 'vitest';

await import('../../../crates/agent-api/src/channels/webchat_surface.js');
await import('../../../crates/agent-api/src/channels/webchat_stream_client.js');

const WIDGET = readFileSync(
	resolve(process.cwd(), '../crates/agent-api/src/channels/webchat_widget.js'),
	'utf8',
);
const KEY = 'wk_' + 'a'.repeat(24);
const CONV = 'wc_' + '0123456789abcdef'.repeat(2);
const TOKEN = 'token-1';
const STORE = 'nonagentic-webchat:' + KEY;

type History = {
	messages: unknown[];
	surfaces?: unknown[];
	csat?: unknown;
};

function executeWidget() {
	const script = document.createElement('script');
	script.setAttribute('data-widget', KEY);
	script.setAttribute('src', 'https://chat.nonagentic.ai/webchat/widget.js');
	document.body.appendChild(script);
	// The IIFE is not a module; run it in the jsdom global scope like the script tag would.
	new Function(WIDGET)();
}

async function flush() {
	for (let i = 0; i < 5; i++) await Promise.resolve();
	await new Promise((r) => setTimeout(r, 0));
}

function stored(extra: Record<string, unknown> = {}) {
	window.sessionStorage.setItem(
		STORE,
		JSON.stringify({
			visitor: 'visitor01',
			messages: [],
			open: false,
			conv: CONV,
			token: TOKEN,
			session: null,
			display: {},
			csat: true,
			attach: true,
			pending: null,
			identified: false,
			signIn: null,
			needSignIn: false,
			...extra,
		}),
	);
}

function historyFetch(history: History) {
	return vi.fn(async (input: string | URL) => {
		const url = String(input);
		if (url.includes('/api/webchat/conversations/' + CONV + '/messages')) {
			return {
				ok: true,
				status: 200,
				json: async () => history,
			};
		}
		return { ok: false, status: 404, json: async () => ({ error: { code: 'not_found' } }) };
	});
}

function widgetRoot(): ShadowRoot {
	const host = document.querySelector('[data-nonagentic-webchat="' + KEY + '"]');
	expect(host).not.toBeNull();
	return (host as HTMLElement).shadowRoot as ShadowRoot;
}

afterEach(() => {
	vi.useRealTimers();
	document.body.innerHTML = '';
	window.sessionStorage.clear();
	vi.restoreAllMocks();
	// biome-ignore lint/performance/noDelete: the widget's host API is replaced per execution
	delete (window as unknown as { nonagenticChat?: unknown }).nonagenticChat;
});

describe('webchat widget history fidelity on resume', () => {
	it('restores citations, the staff author, CSAT buttons and stored surfaces without duplicates', async () => {
		stored();
		const fetchMock = historyFetch({
			messages: [
				{ role: 'customer', text: 'Where is my order?', at_ms: 1 },
				{
					role: 'agent',
					text: 'It ships tomorrow [1].',
					at_ms: 2,
					citations: [
						{
							title: 'Shipping policy',
							provenance: { source_url: 'https://shop.example/shipping' },
						},
					],
				},
				{ role: 'staff', text: 'I can help with that.', at_ms: 3, name: 'Ana' },
				{ role: 'agent', text: 'How did we do? Reply 1–5', at_ms: 4, csat: true },
			],
			csat: { case_id: 'CS-1', state: 'asked', rating: null, open: true },
			surfaces: [
				{
					surfaceId: 'contact_card',
					operations: [
						{
							version: '1.0',
							createSurface: {
								surfaceId: 'contact_card',
								components: [
									{ id: 'root', component: 'Card', child: 'title' },
									{ id: 'title', component: 'Text', text: 'Talk to us' },
								],
								dataModel: {},
							},
						},
					],
				},
			],
		});
		vi.stubGlobal('fetch', fetchMock);
		executeWidget();
		await flush();

		const shadow = widgetRoot();
		// four stored messages once each (no local/stored duplicates)
		expect(shadow.querySelectorAll('.msg').length).toBe(4);
		// the staff reply names its author
		expect(shadow.querySelector('.who')?.textContent).toBe('Ana');
		// the agent reply restores its public citations
		const sources = shadow.querySelector('.sources');
		expect(sources).not.toBeNull();
		expect(sources?.querySelector('.sources-h')?.textContent).toBe('Sources');
		const link = sources?.querySelector('a.source') as HTMLAnchorElement | null;
		expect(link?.textContent).toBe('Shipping policy');
		expect(link?.getAttribute('href')).toBe('https://shop.example/shipping');
		// the open CSAT prompt restores its rating buttons
		const buttons = shadow.querySelectorAll('.csat button');
		expect(buttons.length).toBe(5);
		expect(buttons[0]?.getAttribute('data-csat')).toBe('1');
		// the stored surface is painted
		expect(shadow.querySelector('.surface [data-surface-id="contact_card"]')).not.toBeNull();
		expect(shadow.querySelector('.surface')?.textContent).toContain('Talk to us');
	});

	it('does not show CSAT buttons once the rating was recorded', async () => {
		stored();
		vi.stubGlobal(
			'fetch',
			historyFetch({
				messages: [
					{ role: 'agent', text: 'How did we do? Reply 1–5', at_ms: 1, csat: false },
					{ role: 'agent', text: 'Thank you for your rating!', at_ms: 2 },
				],
				csat: { case_id: 'CS-1', state: 'answered', rating: 5, open: false },
			}),
		);
		executeWidget();
		await flush();
		const shadow = widgetRoot();
		expect(shadow.querySelectorAll('.csat button').length).toBe(0);
		expect(shadow.querySelectorAll('.msg').length).toBe(2);
	});

	it('renders the handover notice with its ETA', async () => {
		stored();
		vi.stubGlobal(
			'fetch',
			historyFetch({
				messages: [
					{
						role: 'agent',
						text: "I've passed this conversation to a colleague. Expect a reply within about 15 minutes.",
						at_ms: 1,
					},
				],
			}),
		);
		executeWidget();
		await flush();
		const shadow = widgetRoot();
		const msg = shadow.querySelector('.msg.assistant');
		expect(msg?.textContent).toContain('within about 15 minutes');
	});
});

describe('webchat widget conversation reads', () => {
	const SESSION = 'session-1';
	const IMAGE = '0199aaaa-0000-7000-8000-000000000001';
	type Call = { url: string; path: string; headers: Record<string, string> };

	/** A chat edge whose history read answers with `history` in turn (a throw = the browser refused the read). */
	function edge(history: (() => unknown)[], events: () => unknown = refuse) {
		const calls: Call[] = [];
		const fetchMock = vi.fn(async (input: string | URL, init?: RequestInit) => {
			const url = String(input);
			const path = new URL(url).pathname
				.replace('/api/webchat/', '')
				.replace('conversations/' + CONV + '/', '');
			calls.push({ url, path, headers: { ...(init?.headers as Record<string, string>) } });
			if (path === 'messages') return (history.length > 1 ? history.shift()! : history[0]!)();
			if (path === 'events') return events();
			if (path.startsWith('attachments/'))
				return { ok: true, status: 200, blob: async () => new Blob(['x']) };
			return { ok: false, status: 503, headers: new Headers(), json: async () => ({}) };
		});
		vi.stubGlobal('fetch', fetchMock);
		return { calls, reads: (path: string) => calls.filter((c) => c.path === path) };
	}
	const refuse = () => {
		throw new TypeError('Failed to fetch');
	};
	const answer = (messages: unknown[]) => () => ({ ok: true, status: 200, json: async () => ({ messages }) });
	const invalidToken = () => ({
		ok: false,
		status: 403,
		json: async () => ({ error: { code: 'invalid_token' } }),
	});
	const savedConversation = () => JSON.parse(window.sessionStorage.getItem(STORE)!).conv;

	it('sends the conversation token and the session in headers, never in a URL', async () => {
		vi.useFakeTimers();
		vi.stubGlobal('URL', Object.assign(URL, { createObjectURL: () => 'blob:x', revokeObjectURL: () => {} }));
		stored({ session: SESSION });
		const { calls, reads } = edge([
			answer([
				{
					role: 'agent',
					text: 'Here it is.',
					attachments: [{ id: IMAGE, media_type: 'image/png', display_name: 'a.png', byte_size: 1 }],
				},
			]),
		]);
		executeWidget();
		await vi.advanceTimersByTimeAsync(1000);

		expect(reads('events').length).toBeGreaterThan(1);
		for (const path of ['messages', 'events', 'attachments/' + IMAGE]) {
			expect(reads(path)[0]?.headers, path).toMatchObject({
				'x-webchat-token': TOKEN,
				authorization: 'Bearer ' + SESSION,
			});
		}
		for (const { url } of calls) {
			expect(url).not.toMatch(/token=|session=/);
			expect(url).not.toContain(TOKEN);
			expect(url).not.toContain(SESSION);
		}
	});

	it('reads the history again after a read the browser or an older replica refused', async () => {
		vi.useFakeTimers();
		stored({ session: SESSION });
		const { reads } = edge([
			refuse,
			invalidToken,
			answer([{ role: 'staff', text: 'I am here.', name: 'Ana' }]),
		]);
		executeWidget();
		await vi.advanceTimersByTimeAsync(0);
		expect(reads('messages')).toHaveLength(1);
		await vi.advanceTimersByTimeAsync(1000);
		expect(reads('messages')).toHaveLength(2);
		expect(savedConversation()).toBe(CONV);
		await vi.advanceTimersByTimeAsync(2000);
		expect(reads('messages')).toHaveLength(3);
		expect(widgetRoot().querySelector('.msg')?.textContent).toContain('I am here.');
		await vi.advanceTimersByTimeAsync(120000);
		expect(reads('messages')).toHaveLength(3);
	});

	it('stops after six more reads and then drops a conversation whose token stays refused', async () => {
		vi.useFakeTimers();
		stored({ session: SESSION });
		const { reads } = edge([invalidToken]);
		executeWidget();
		await vi.advanceTimersByTimeAsync(300000);
		expect(reads('messages')).toHaveLength(7);
		expect(savedConversation()).toBeNull();
	});

	it('closes the stream when a repeated read ends the conversation', async () => {
		vi.useFakeTimers();
		stored({ session: SESSION });
		const ended = () => ({
			ok: false,
			status: 401,
			json: async () => ({ error: { code: 'session_invalid' } }),
		});
		const { calls, reads } = edge([refuse, ended]);
		executeWidget();
		await vi.advanceTimersByTimeAsync(1000);
		expect(savedConversation()).toBeNull();
		const before = reads('events').length;
		expect(before).toBeGreaterThan(0);
		await vi.advanceTimersByTimeAsync(120000);
		expect(reads('events')).toHaveLength(before);
		expect(calls.filter((c) => c.url.includes('/conversations/null/'))).toEqual([]);
	});

	it('keeps a card the stream delivered while a repeated read was under way', async () => {
		vi.useFakeTimers();
		stored({ session: SESSION });
		const card = (text: string) => [
			{
				version: '1.0',
				createSurface: {
					surfaceId: 'card',
					components: [{ id: 'root', component: 'Text', text }],
					dataModel: {},
				},
			},
		];
		const read = (text: string) => ({
			ok: true,
			status: 200,
			json: async () => ({ messages: [], surfaces: [{ surfaceId: 'card', operations: card(text) }] }),
		});
		const after = (ms: number, value: unknown) => new Promise((done) => setTimeout(() => done(value), ms));
		const frame = JSON.stringify({ id: 'srf_card', kind: 'surface', text: '', surface: card('New card') });
		const chunks = [
			() => after(200, { done: false, value: new TextEncoder().encode(`data: ${frame}\n\n`) }),
			() => new Promise(() => {}),
		];
		let connects = 0;
		const { reads } = edge([refuse, () => after(500, read('Old card')), () => read('New card')], () => {
			// the first connect fails like the first read; the second one is open during the second read
			if (++connects === 1) return refuse();
			return {
				ok: true,
				status: 200,
				headers: new Headers(),
				body: { getReader: () => ({ read: () => chunks.shift()!(), cancel: async () => {} }) },
			};
		});
		executeWidget();
		const shown = () => widgetRoot().querySelector('.surface')?.textContent;
		await vi.advanceTimersByTimeAsync(1300);
		expect(shown()).toContain('New card');
		await vi.advanceTimersByTimeAsync(300);
		expect(reads('messages')).toHaveLength(2);
		expect(shown()).toContain('New card');
		await vi.advanceTimersByTimeAsync(2000);
		expect(reads('messages')).toHaveLength(3);
		expect(shown()).toContain('New card');
	});
});

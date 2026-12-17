// The public webchat widget's reload/resume fidelity: the stored history read restores citations, the staff
// author's display name, the CSAT prompt buttons and the stored A2UI surfaces, without showing duplicated turns.
// jsdom environment; the widget is a plain browser IIFE, executed per test against a fresh DOM.
import { readFileSync } from 'node:fs';
import { resolve } from 'node:path';
import { afterEach, describe, expect, it, vi } from 'vitest';

await import('../../../crates/agent-api/src/channels/webchat_surface.js');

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

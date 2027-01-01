// The public webchat widget runtime (crates/agent-api/src/channels/webchat_widget.js): 10-locale chrome + RTL,
// locale in POST bodies, Retry-After on session/message POSTs, distinct handover notices, id-aware dedupe, the host
// open API and click bindings, and the A2UI surface action POST payload.
import { readFileSync } from 'node:fs';
import { createRequire } from 'node:module';
import { join } from 'node:path';
import { describe, expect, it, vi } from 'vitest';

const require = createRequire(import.meta.url);
const { JSDOM } = require('jsdom') as {
	JSDOM: new (html: string, opts?: Record<string, unknown>) => { window: any };
};

const CHANNEL_DIR = join(process.cwd(), '..', 'crates', 'agent-api', 'src', 'channels');
const readJs = (name: string) => readFileSync(join(CHANNEL_DIR, name), 'utf8');
const SCRIPTS = {
	markdown: readJs('webchat_markdown.js'),
	stream: readJs('webchat_stream_client.js'),
	surface: readJs('webchat_surface.js'),
	widget: readJs('webchat_widget.js'),
};

const WIDGET_KEY = 'wk_aaaaaaaaaaaaaaaaaaaaaaaa';
const STORE_KEY = `nonagentic-webchat:${WIDGET_KEY}`;
const CONV = `wc_${'a'.repeat(32)}`;

type HeaderMap = Record<string, string>;
type MockRes = {
	status: number;
	ok: boolean;
	headers: { get(name: string): string | null };
	json(): Promise<unknown>;
	text(): Promise<string>;
	body: unknown;
};

function headers(entries: HeaderMap = {}) {
	const lower: HeaderMap = {};
	for (const [k, v] of Object.entries(entries)) lower[k.toLowerCase()] = v;
	return { get: (name: string) => lower[name.toLowerCase()] ?? null };
}

function jsonRes(status: number, body: unknown, extra: HeaderMap = {}): MockRes {
	return {
		status,
		ok: status >= 200 && status < 300,
		headers: headers({ 'content-type': 'application/json', ...extra }),
		json: async () => body,
		text: async () => JSON.stringify(body),
		body: null,
	};
}

function sseRes(text: string): MockRes {
	const chunk = new TextEncoder().encode(text);
	let done = false;
	const body = {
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
		cancel: async () => {},
	};
	return {
		status: 200,
		ok: true,
		headers: headers({ 'content-type': 'text/event-stream' }),
		json: async () => ({}),
		text: async () => text,
		body,
	};
}

type Call = { url: string; method: string; body: any; init: any };
type FetchMock = (url: string, init?: any) => Promise<MockRes>;

function recordingFetch(fn: FetchMock) {
	const calls: Call[] = [];
	const mock = vi.fn(async (url: string, init?: any) => {
		let parsed: any = null;
		if (init && typeof init.body === 'string') {
			try {
				parsed = JSON.parse(init.body);
			} catch {
				parsed = init.body;
			}
		}
		calls.push({ url, method: (init && init.method) || 'GET', body: parsed, init });
		return fn(url, init);
	});
	return { mock, calls };
}

function makeClock(win: any) {
	let now = 0;
	let nextId = 1;
	const timers = new Map<number, { id: number; fn: () => void; at: number }>();
	win.setTimeout = (fn: () => void, ms?: number) => {
		const id = nextId++;
		timers.set(id, { id, fn, at: now + Math.max(0, Number(ms) || 0) });
		return id;
	};
	win.clearTimeout = (id: number) => {
		timers.delete(id);
	};
	function advance(ms: number) {
		const target = now + ms;
		for (;;) {
			let pick: { id: number; fn: () => void; at: number } | null = null;
			for (const t of timers.values()) {
				if (t.at <= target && (!pick || t.at < pick.at)) pick = t;
			}
			if (!pick) break;
			timers.delete(pick.id);
			now = Math.max(now, pick.at);
			pick.fn();
		}
		now = target;
	}
	function pending() {
		return Array.from(timers.values()).map((t) => ({ id: t.id, delay: t.at - now }));
	}
	return { advance, pending };
}

async function flush(rounds = 6) {
	for (let i = 0; i < rounds; i++) {
		await Promise.resolve();
		await new Promise((r) => setTimeout(r, 0));
	}
}

function stored(over: Record<string, unknown> = {}) {
	return {
		visitor: 'visitor-12345678',
		messages: [],
		open: false,
		conv: null,
		token: null,
		session: null,
		display: {},
		csat: true,
		attach: true,
		pending: null,
		identified: false,
		signIn: null,
		needSignIn: false,
		...over,
	};
}

function activeStored(over: Record<string, unknown> = {}) {
	return stored({
		open: true,
		conv: CONV,
		token: 'conv-token',
		session: 'sess-1',
		...over,
	});
}

type LoadOpts = {
	htmlLang?: string | null;
	scriptAttrs?: Record<string, string>;
	body?: string;
	stored?: Record<string, unknown> | null;
	fetch?: FetchMock;
	navigatorLanguage?: string;
};

function loadWidget(opts: LoadOpts = {}) {
	const attrs: Record<string, string> = {
		src: 'https://chat.example/webchat/widget.js',
		'data-widget': WIDGET_KEY,
		...(opts.scriptAttrs || {}),
	};
	const attrStr = Object.entries(attrs)
		.map(([k, v]) => `${k}="${v}"`)
		.join(' ');
	const htmlLang = opts.htmlLang === undefined ? 'en' : opts.htmlLang;
	const langAttr = htmlLang === null ? '' : ` lang="${htmlLang}"`;
	const body = opts.body || '<button class="cb-open">Legacy</button><button data-open-chat="1">Open</button>';
	const html = `<!doctype html><html${langAttr}><head></head><body>${body}<script ${attrStr}></script></body></html>`;
	const dom = new JSDOM(html, {
		url: 'https://shop.example/',
		runScripts: 'outside-only',
		pretendToBeVisual: true,
	});
	const win = dom.window;
	if (opts.navigatorLanguage) {
		Object.defineProperty(win.navigator, 'language', {
			value: opts.navigatorLanguage,
			configurable: true,
		});
	}
	win.TextDecoder = TextDecoder;
	win.AbortController = win.AbortController || AbortController;
	const clock = makeClock(win);
	const fallback: FetchMock = async () => jsonRes(404, { error: { code: 'not_found' } });
	const rec = recordingFetch(opts.fetch || fallback);
	win.fetch = rec.mock;
	if (opts.stored) win.sessionStorage.setItem(STORE_KEY, JSON.stringify(opts.stored));
	win.eval(SCRIPTS.markdown);
	win.eval(SCRIPTS.stream);
	win.eval(SCRIPTS.surface);
	win.eval(SCRIPTS.widget);
	const host = win.document.querySelector(`[data-nonagentic-webchat="${WIDGET_KEY}"]`) as HTMLElement | null;
	const shadow = host ? (host.shadowRoot as ShadowRoot) : null;
	const $ = (sel: string) => (shadow ? (shadow.querySelector(sel) as HTMLElement | null) : null);
	const click = (el: Element) => {
		el.dispatchEvent(new win.MouseEvent('click', { bubbles: true, cancelable: true }));
	};
	return {
		dom,
		win,
		clock,
		rec,
		host,
		shadow,
		$,
		click,
		panel: () => $('.panel') as HTMLElement,
		list: () => $('.list') as HTMLElement,
		status: () => $('.status') as HTMLElement,
		input: () => $('textarea') as HTMLTextAreaElement,
	};
}

function readStored(win: any) {
	const raw = win.sessionStorage.getItem(STORE_KEY);
	return raw ? JSON.parse(raw) : null;
}

describe('webchat widget locale chrome', () => {
	it('renders all 10 locales with RTL for ar/he and a localized default disclosure', () => {
		for (const locale of ['en', 'nl', 'pl', 'fr', 'es', 'de', 'ar', 'he', 'zh', 'ru']) {
			const w = loadWidget({ htmlLang: locale });
			const root = w.shadow?.querySelector('.root') as HTMLElement;
			expect(root.getAttribute('dir')).toBe(locale === 'ar' || locale === 'he' ? 'rtl' : 'ltr');
			expect(root.getAttribute('lang')).toBe(locale);
			expect(w.$('.panel')?.getAttribute('lang')).toBe(locale);
			expect(w.$('.disclosure')?.textContent).toBeTruthy();
			if (locale === 'en') {
				expect(w.input().getAttribute('placeholder')).toBe('Type a message');
				expect(w.$('.send')?.textContent).toBe('Send');
				expect(w.$('.disclosure')?.textContent).toContain('AI assistant');
			} else {
				expect(w.input().getAttribute('placeholder')).not.toBe('Type a message');
				expect(w.$('.send')?.textContent).not.toBe('Send');
			}
			if (locale === 'ar') {
				expect(root.getAttribute('dir')).toBe('rtl');
				expect(w.input().getAttribute('placeholder')).toBe('اكتب رسالة');
				expect(w.$('.send')?.textContent).toBe('إرسال');
				expect(w.$('.close')?.getAttribute('aria-label')).toBe('إغلاق الدردشة');
				expect(w.$('.launcher')?.getAttribute('aria-label')).toBe('افتح الدردشة');
				expect(w.$('.disclosure')?.textContent).toContain('مساعد ذكاء اصطناعي');
				const styles = w.shadow?.querySelector('style')?.textContent || '';
				if (styles) expect(styles).toContain('[dir="rtl"]');
			}
			w.dom.window.close();
		}
	});

	it('falls back to data-lang and navigator.language, and keeps an admin disclosure', () => {
		const byAttr = loadWidget({ htmlLang: null, scriptAttrs: { 'data-lang': 'nl' } });
		expect(byAttr.input().getAttribute('placeholder')).toBe('Typ een bericht');
		expect(byAttr.$('.disclosure')?.textContent).toContain('AI-assistent');
		byAttr.dom.window.close();

		const byNav = loadWidget({ htmlLang: null, navigatorLanguage: 'pl' });
		expect(byNav.input().getAttribute('placeholder')).toBe('Napisz wiadomość');
		expect(byNav.$('.send')?.textContent).toBe('Wyślij');
		byNav.dom.window.close();

		const admin = loadWidget({
			htmlLang: 'fr',
			stored: stored({ display: { disclosure: 'Custom admin disclosure' } }),
		});
		expect(admin.$('.disclosure')?.textContent).toBe('Custom admin disclosure');
		admin.dom.window.close();
	});

	it('localizes attachment refusal statuses', async () => {
		const w = loadWidget({ htmlLang: 'de' });
		const fileInput = w.$('input[type="file"]') as HTMLInputElement;
		const file = new w.win.File(['x'], 'note.txt', { type: 'text/plain' });
		Object.defineProperty(fileInput, 'files', { value: [file], configurable: true });
		fileInput.dispatchEvent(new w.win.Event('change', { bubbles: true }));
		await flush();
		expect(w.status().textContent).toContain('Dieser Dateityp wird nicht unterstützt');
		w.dom.window.close();
	});
});

describe('webchat widget transport', () => {
	it('sends the detected locale on session and message POSTs', async () => {
		const w = loadWidget({
			htmlLang: 'fr',
			fetch: async (url) => {
				if (url.endsWith('/api/webchat/sessions')) {
					return jsonRes(201, {
						session_token: 'sess-1',
						display: {},
						csat_enabled: false,
						attachments: true,
					});
				}
				if (url.endsWith('/api/webchat/messages')) {
					return jsonRes(200, {
						status: 'answered',
						text: 'Bonjour',
						conversation_id: CONV,
						token: 'conv-token',
					});
				}
				if (url.includes('/events')) return jsonRes(403, { error: { code: 'forbidden' } });
				return jsonRes(404, {});
			},
		});
		w.click(w.$('.launcher') as Element);
		await flush();
		const sessionCalls = w.rec.calls.filter((c) => c.url.endsWith('/api/webchat/sessions'));
		expect(sessionCalls).toHaveLength(1);
		expect(sessionCalls[0]?.body.locale).toBe('fr');
		expect(sessionCalls[0]?.body.widget_key).toBe(WIDGET_KEY);

		w.input().value = 'Salut';
		w.$('form')?.dispatchEvent(new w.win.Event('submit', { bubbles: true, cancelable: true }));
		await flush();
		const msgCalls = w.rec.calls.filter(
			(c) => c.url.endsWith('/api/webchat/messages') && c.method === 'POST',
		);
		expect(msgCalls).toHaveLength(1);
		expect(msgCalls[0]?.body.locale).toBe('fr');
		expect(msgCalls[0]?.body.messages.at(-1)).toEqual({ role: 'user', text: 'Salut' });
		await flush();
		expect(w.list().textContent).toContain('Bonjour');
		w.dom.window.close();
	});

	it('honours Retry-After seconds on a 429 message POST, retrying once with the same message_id', async () => {
		let messagePosts = 0;
		const w = loadWidget({
			htmlLang: 'nl',
			fetch: async (url) => {
				if (url.endsWith('/api/webchat/sessions')) {
					return jsonRes(201, { session_token: 'sess-1', display: {}, csat_enabled: false });
				}
				if (url.endsWith('/api/webchat/messages')) {
					messagePosts += 1;
					if (messagePosts === 1) {
						return jsonRes(429, { error: { code: 'rate_limited' } }, { 'retry-after': '2' });
					}
					return jsonRes(200, {
						status: 'answered',
						text: 'Antwoord',
						conversation_id: CONV,
						token: 'conv-token',
					});
				}
				if (url.includes('/events')) return jsonRes(403, { error: { code: 'forbidden' } });
				return jsonRes(404, {});
			},
		});
		w.click(w.$('.launcher') as Element);
		await flush();
		w.input().value = 'Hallo';
		w.$('form')?.dispatchEvent(new w.win.Event('submit', { bubbles: true, cancelable: true }));
		await flush();

		const messageCalls = () =>
			w.rec.calls.filter((c) => c.url.endsWith('/api/webchat/messages') && c.method === 'POST');
		expect(messageCalls()).toHaveLength(1);
		expect(w.status().textContent).toContain('2');
		expect(w.status().textContent).toMatch(/seconden/);
		const timers = w.clock.pending();
		expect(timers.some((t) => t.delay >= 1900 && t.delay <= 2100)).toBe(true);

		w.clock.advance(2000);
		await flush();
		expect(messageCalls()).toHaveLength(2);
		expect(messageCalls()[1]?.body.message_id).toBe(messageCalls()[0]?.body.message_id);
		expect(messageCalls()[1]?.body.locale).toBe('nl');
		expect(w.list().textContent).toContain('Antwoord');
		expect(w.status().textContent).toBe('');
		w.dom.window.close();
	});

	it('honours an HTTP-date Retry-After on a session POST and retries once', async () => {
		let sessionPosts = 0;
		const w = loadWidget({
			htmlLang: 'en',
			fetch: async (url) => {
				if (url.endsWith('/api/webchat/sessions')) {
					sessionPosts += 1;
					if (sessionPosts === 1) {
						return jsonRes(
							429,
							{ error: { code: 'rate_limited' } },
							{ 'retry-after': new Date(Date.now() + 3000).toUTCString() },
						);
					}
					return jsonRes(201, { session_token: 'sess-1', display: {}, csat_enabled: false });
				}
				if (url.includes('/events')) return jsonRes(403, { error: { code: 'forbidden' } });
				return jsonRes(404, {});
			},
		});
		w.click(w.$('.launcher') as Element);
		await flush();
		const sessionCalls = () =>
			w.rec.calls.filter((c) => c.url.endsWith('/api/webchat/sessions') && c.method === 'POST');
		expect(sessionCalls()).toHaveLength(1);
		expect(w.status().textContent).toMatch(/3 seconds/);
		const pending = w.clock.pending();
		expect(pending.some((t) => t.delay > 1500 && t.delay <= 3100)).toBe(true);
		w.clock.advance(3100);
		await flush();
		expect(sessionCalls()).toHaveLength(2);
		expect(sessionCalls()[1]?.body.locale).toBe('en');
		expect(readStored(w.win).session).toBe('sess-1');
		w.dom.window.close();
	});

	it('bounds the Retry-After retry to one attempt and offers the localized retry action', async () => {
		let messagePosts = 0;
		const w = loadWidget({
			htmlLang: 'en',
			fetch: async (url) => {
				if (url.endsWith('/api/webchat/sessions')) {
					return jsonRes(201, { session_token: 'sess-1', display: {}, csat_enabled: false });
				}
				if (url.endsWith('/api/webchat/messages')) {
					messagePosts += 1;
					return jsonRes(429, { error: { code: 'rate_limited' } }, { 'retry-after': '1' });
				}
				return jsonRes(404, {});
			},
		});
		w.click(w.$('.launcher') as Element);
		await flush();
		w.input().value = 'Hallo';
		w.$('form')?.dispatchEvent(new w.win.Event('submit', { bubbles: true, cancelable: true }));
		await flush();
		const messageCalls = () =>
			w.rec.calls.filter((c) => c.url.endsWith('/api/webchat/messages') && c.method === 'POST');
		expect(messageCalls()).toHaveLength(1);
		w.clock.advance(1000);
		await flush();
		expect(messageCalls()).toHaveLength(2);
		expect(messageCalls()[1]?.body.message_id).toBe(messageCalls()[0]?.body.message_id);
		w.clock.advance(60000);
		await flush();
		expect(messageCalls()).toHaveLength(2);
		expect(messagePosts).toBe(2);
		expect(w.$('.status .retry')?.textContent).toBe('Try again');
		expect(w.status().textContent).toMatch(/Please wait a moment/);
		w.dom.window.close();
	});
});

describe('webchat widget messages', () => {
	it('renders handover_notice as a distinct notice row with ETA', async () => {
		const events =
			'event: message\nid: msg/1\ndata: {"id":"msg/1","kind":"handover_notice","text":"Handed to a colleague.","eta_minutes":5}\n\n';
		const w = loadWidget({
			htmlLang: 'en',
			stored: activeStored(),
			fetch: async (url, init) => {
				if (url.endsWith('/api/webchat/sessions') && init?.method === 'POST') {
					return jsonRes(200, { session_token: 'sess-1', display: {}, csat_enabled: true });
				}
				if (url.endsWith('/messages') && init?.method !== 'POST')
					return jsonRes(200, { messages: [], attachments: true });
				if (url.includes('/events')) return sseRes(events);
				return jsonRes(404, {});
			},
		});
		await flush(10);
		const notice = w.shadow?.querySelector('.notice.handover-notice') as HTMLElement | null;
		expect(notice).not.toBeNull();
		expect(notice?.getAttribute('role')).toBe('status');
		expect(notice?.getAttribute('data-kind')).toBe('handover_notice');
		expect(notice?.textContent).toContain('Handover notice:');
		expect(notice?.textContent).toContain('Handed to a colleague.');
		expect(notice?.textContent).toContain('Expected reply within about 5 minutes.');
		expect(w.shadow?.querySelectorAll('.msg.assistant').length).toBe(0);
		w.dom.window.close();
	});

	it('renders two distinct identical replies twice and a duplicate echo once', async () => {
		const frame = (id: string) =>
			`event: message\nid: ${id}\ndata: {"id":"${id}","kind":"text","text":"Yes"}\n\n`;
		const w = loadWidget({
			htmlLang: 'en',
			stored: activeStored(),
			fetch: async (url, init) => {
				if (url.endsWith('/api/webchat/sessions') && init?.method === 'POST') {
					return jsonRes(200, { session_token: 'sess-1', display: {}, csat_enabled: true });
				}
				if (url.endsWith('/messages') && init?.method !== 'POST')
					return jsonRes(200, { messages: [], attachments: true });
				if (url.includes('/events')) return sseRes(frame('msg/a') + frame('msg/b') + frame('msg/a'));
				return jsonRes(404, {});
			},
		});
		await flush(10);
		const bubbles = Array.from(w.shadow?.querySelectorAll('.msg.assistant') || []).map((n) => n.textContent);
		expect(bubbles).toEqual(['Yes', 'Yes']);
		const saved = readStored(w.win);
		expect(saved.messages.map((m: any) => m.id)).toEqual(['msg/a', 'msg/b']);
		w.dom.window.close();
	});
});

describe('webchat widget open API, click bindings and surfaces', () => {
	it('drives open/close/toggle/reset and binds .cb-open and [data-open-chat]', async () => {
		let sessions = 0;
		const w = loadWidget({
			htmlLang: 'en',
			fetch: async (url) => {
				if (url.endsWith('/api/webchat/sessions')) {
					sessions += 1;
					return jsonRes(201, {
						session_token: `sess-${sessions}`,
						display: {},
						csat_enabled: false,
					});
				}
				if (url.includes('/events')) return jsonRes(403, { error: { code: 'forbidden' } });
				return jsonRes(404, {});
			},
		});
		const api = w.win.nonagenticChat;
		expect(typeof api.open).toBe('function');
		expect(typeof api.close).toBe('function');
		expect(typeof api.toggle).toBe('function');
		expect(typeof api.reset).toBe('function');
		const events: string[] = [];
		api.on('open', () => events.push('open'));
		api.on('close', () => events.push('close'));

		w.click(w.shadow?.ownerDocument.querySelector('.cb-open') as Element);
		await flush();
		expect(w.panel().hidden).toBe(false);
		expect(events).toContain('open');
		expect(readStored(w.win).session).toBe('sess-1');

		api.close();
		expect(w.panel().hidden).toBe(true);
		expect(events).toContain('close');

		w.click(w.shadow?.ownerDocument.querySelector('[data-open-chat]') as Element);
		expect(w.panel().hidden).toBe(false);
		api.toggle();
		expect(w.panel().hidden).toBe(true);
		api.toggle();
		expect(w.panel().hidden).toBe(false);
		api.close();

		api.reset();
		const cleared = readStored(w.win);
		expect(cleared.session).toBeNull();
		expect(cleared.messages).toEqual([]);
		expect(cleared.conv).toBeNull();
		api.open();
		await flush();
		expect(w.panel().hidden).toBe(false);
		expect(sessions).toBe(2);
		expect(readStored(w.win).session).toBe('sess-2');
		w.dom.window.close();
	});

	it('lets data-attr override the primary opener attribute while keeping .cb-open', async () => {
		const w = loadWidget({
			htmlLang: 'en',
			scriptAttrs: { 'data-attr': 'data-launch-chat' },
			body: '<button class="cb-open">Legacy</button><button data-open-chat="1">Old</button><button data-launch-chat="1">Launch</button>',
			fetch: async (url) => {
				if (url.endsWith('/api/webchat/sessions')) {
					return jsonRes(201, { session_token: 'sess-1', display: {}, csat_enabled: false });
				}
				if (url.includes('/events')) return jsonRes(403, { error: { code: 'forbidden' } });
				return jsonRes(404, {});
			},
		});
		const doc = w.shadow?.ownerDocument as Document;
		w.click(doc.querySelector('[data-open-chat]') as Element);
		await flush();
		expect(w.panel().hidden).toBe(true);
		w.click(doc.querySelector('[data-launch-chat]') as Element);
		await flush();
		expect(w.panel().hidden).toBe(false);
		w.win.nonagenticChat.close();
		w.click(doc.querySelector('.cb-open') as Element);
		expect(w.panel().hidden).toBe(false);
		w.dom.window.close();
	});

	it('posts a surface button action with the typed context and sends no typed message text', async () => {
		const surfaceFrame = JSON.stringify({
			id: 'srf_contact_card',
			kind: 'surface',
			text: '',
			surface: [
				{
					version: '1.0',
					createSurface: {
						surfaceId: 'contact_card',
						components: [
							{ id: 'root', component: 'Card', child: 'col' },
							{ id: 'col', component: 'Column', children: ['cta'] },
							{
								id: 'cta',
								component: 'Button',
								variant: 'primary',
								child: 'btn',
								action: {
									event: {
										name: 'contact_request',
										context: { email: 'ada@example.com', kind: 'card' },
									},
								},
							},
							{ id: 'btn', component: 'Text', text: 'Contact us' },
						],
						dataModel: {},
					},
				},
			],
		});
		const sse = `event: message\nid: srf_contact_card\ndata: ${surfaceFrame}\n\n`;
		const w = loadWidget({
			htmlLang: 'en',
			stored: activeStored(),
			fetch: async (url, init) => {
				if (url.endsWith('/api/webchat/sessions') && init?.method === 'POST') {
					return jsonRes(200, { session_token: 'sess-1', display: {}, csat_enabled: true });
				}
				if (url.endsWith('/messages') && init?.method !== 'POST')
					return jsonRes(200, { messages: [], attachments: true });
				if (url.includes('/events')) return sseRes(sse);
				if (url.endsWith('/api/webchat/messages') && init?.method === 'POST') {
					return jsonRes(200, {
						status: 'answered',
						text: 'Thanks',
						conversation_id: CONV,
						token: 'conv-token',
					});
				}
				return jsonRes(404, {});
			},
		});
		await flush(10);
		const button = w.shadow?.querySelector('button.a2ui-btn') as HTMLButtonElement | null;
		expect(button).not.toBeNull();
		w.click(button as Element);
		await flush();

		const post = w.rec.calls.find((c) => c.url.endsWith('/api/webchat/messages') && c.method === 'POST');
		expect(post).toBeTruthy();
		expect(post?.body.messages).toEqual([]);
		expect(post?.body.locale).toBe('en');
		expect(Object.keys(post?.body.action).sort()).toEqual([
			'context',
			'name',
			'sourceComponentId',
			'surfaceId',
			'timestamp',
		]);
		expect(post?.body.action).toMatchObject({
			surfaceId: 'contact_card',
			name: 'contact_request',
			sourceComponentId: 'cta',
			context: { email: 'ada@example.com', kind: 'card' },
		});
		expect(new Date(post?.body.action.timestamp).toISOString()).toBe(post?.body.action.timestamp);
		expect(JSON.stringify(post?.body.messages)).not.toContain('ada@example.com');
		w.dom.window.close();
	});
});

describe('webchat widget retry_after_s hints', () => {
	it('applies retry_after_s from an answered JSON response and blocks sending until it elapses', async () => {
		let messagePosts = 0;
		const w = loadWidget({
			htmlLang: 'en',
			fetch: async (url) => {
				if (url.endsWith('/api/webchat/sessions')) {
					return jsonRes(201, { session_token: 'sess-1', display: {}, csat_enabled: false });
				}
				if (url.endsWith('/api/webchat/messages')) {
					messagePosts += 1;
					if (messagePosts === 1) {
						return jsonRes(200, {
							status: 'answered',
							text: 'The image service is busy.',
							conversation_id: CONV,
							token: 'conv-token',
							retry_after_s: 2,
						});
					}
					return jsonRes(200, {
						status: 'answered',
						text: 'Done.',
						conversation_id: CONV,
						token: 'conv-token',
					});
				}
				if (url.includes('/events')) return jsonRes(403, { error: { code: 'forbidden' } });
				return jsonRes(404, {});
			},
		});
		w.click(w.$('.launcher') as Element);
		await flush();
		w.input().value = 'draw a fox';
		w.$('form')?.dispatchEvent(new w.win.Event('submit', { bubbles: true, cancelable: true }));
		await flush();
		const messageCalls = () =>
			w.rec.calls.filter((c) => c.url.endsWith('/api/webchat/messages') && c.method === 'POST');
		expect(messageCalls()).toHaveLength(1);
		expect(w.status().textContent).toContain('2 seconds');
		expect((w.$('.send') as HTMLButtonElement).disabled).toBe(true);
		expect(w.clock.pending().some((t) => t.delay === 2000)).toBe(true);
		// a send during the retry window is refused locally, not posted
		w.input().value = 'again';
		w.$('form')?.dispatchEvent(new w.win.Event('submit', { bubbles: true, cancelable: true }));
		await flush();
		expect(messageCalls()).toHaveLength(1);
		w.clock.advance(2000);
		await flush();
		expect(w.status().textContent).toBe('');
		expect((w.$('.send') as HTMLButtonElement).disabled).toBe(false);
		w.input().value = 'again';
		w.$('form')?.dispatchEvent(new w.win.Event('submit', { bubbles: true, cancelable: true }));
		await flush();
		expect(messageCalls()).toHaveLength(2);
		expect(w.list().textContent).toContain('Done.');
		w.dom.window.close();
	});

	it('reads Retry-After on a 200 answered JSON response', async () => {
		const w = loadWidget({
			htmlLang: 'en',
			fetch: async (url) => {
				if (url.endsWith('/api/webchat/sessions')) {
					return jsonRes(201, { session_token: 'sess-1', display: {}, csat_enabled: false });
				}
				if (url.endsWith('/api/webchat/messages')) {
					return jsonRes(
						200,
						{
							status: 'answered',
							text: 'Busy.',
							conversation_id: CONV,
							token: 'conv-token',
						},
						{ 'retry-after': '1' },
					);
				}
				if (url.includes('/events')) return jsonRes(403, { error: { code: 'forbidden' } });
				return jsonRes(404, {});
			},
		});
		w.click(w.$('.launcher') as Element);
		await flush();
		w.input().value = 'hello';
		w.$('form')?.dispatchEvent(new w.win.Event('submit', { bubbles: true, cancelable: true }));
		await flush();
		expect(w.status().textContent).toMatch(/1 second/);
		expect((w.$('.send') as HTMLButtonElement).disabled).toBe(true);
		w.dom.window.close();
	});

	it('applies retry_after_s from an in-process SSE done frame', async () => {
		const done = 'event: delta\ndata: {"text":"Busy."}\n\nevent: done\ndata: {"retry_after_s":2}\n\n';
		const w = loadWidget({
			htmlLang: 'en',
			fetch: async (url) => {
				if (url.endsWith('/api/webchat/sessions')) {
					return jsonRes(201, { session_token: 'sess-1', display: {}, csat_enabled: false });
				}
				if (url.endsWith('/api/webchat/messages')) return sseRes(done);
				if (url.includes('/events')) return jsonRes(403, { error: { code: 'forbidden' } });
				return jsonRes(404, {});
			},
		});
		w.click(w.$('.launcher') as Element);
		await flush();
		w.input().value = 'draw a fox';
		w.$('form')?.dispatchEvent(new w.win.Event('submit', { bubbles: true, cancelable: true }));
		await flush();
		expect(w.list().textContent).toContain('Busy.');
		expect(w.status().textContent).toContain('2 seconds');
		expect((w.$('.send') as HTMLButtonElement).disabled).toBe(true);
		w.dom.window.close();
	});

	it('applies retry_after_s from a customer SSE message frame and clears it after the wait', async () => {
		let eventCalls = 0;
		const frame =
			'event: message\nid: msg/1\ndata: {"id":"msg/1","kind":"text","text":"Please wait","retry_after_s":3}\n\n';
		const w = loadWidget({
			htmlLang: 'en',
			stored: activeStored(),
			fetch: async (url, init) => {
				if (url.endsWith('/api/webchat/sessions') && init?.method === 'POST') {
					return jsonRes(200, { session_token: 'sess-1', display: {}, csat_enabled: true });
				}
				if (url.endsWith('/messages') && init?.method !== 'POST')
					return jsonRes(200, { messages: [], attachments: true });
				if (url.includes('/events')) {
					eventCalls += 1;
					if (eventCalls === 1) return sseRes(frame);
					return jsonRes(403, { error: { code: 'forbidden' } });
				}
				return jsonRes(404, {});
			},
		});
		await flush(10);
		expect(w.list().textContent).toContain('Please wait');
		expect(w.status().textContent).toContain('3 seconds');
		expect((w.$('.send') as HTMLButtonElement).disabled).toBe(true);
		w.clock.advance(3000);
		await flush(10);
		expect(w.status().textContent).toBe('');
		expect((w.$('.send') as HTMLButtonElement).disabled).toBe(false);
		w.dom.window.close();
	});
});

describe('webchat widget core SSE answers', () => {
	it('persists conversation_id and token from the core SSE done frame and sends them on the next message', async () => {
		const firstStream = [
			': connected',
			'event: delta\ndata: {"text":"Hello "}',
			'event: delta\ndata: {"text":"streaming answer"}',
			`event: done\ndata: ${JSON.stringify({
				status: 'answered',
				conversation_id: CONV,
				token: 'conv-token',
			})}`,
			'',
		].join('\n\n');
		const secondStream = [
			': connected',
			`event: delta\ndata: ${JSON.stringify({ text: 'How did we do?' })}`,
			`event: done\ndata: ${JSON.stringify({
				status: 'answered',
				kind: 'csat_request',
				conversation_id: CONV,
				token: 'conv-token',
			})}`,
			'',
		].join('\n\n');
		let messagePosts = 0;
		const w = loadWidget({
			htmlLang: 'en',
			fetch: async (url, init) => {
				if (url.endsWith('/api/webchat/sessions') && init?.method === 'POST') {
					return jsonRes(201, { session_token: 'sess-1', display: {}, csat_enabled: true });
				}
				if (url.endsWith('/api/webchat/messages') && init?.method === 'POST') {
					messagePosts += 1;
					return sseRes(messagePosts === 1 ? firstStream : secondStream);
				}
				if (url.includes('/events')) return jsonRes(403, { error: { code: 'forbidden' } });
				return jsonRes(404, {});
			},
		});
		w.click(w.$('.launcher') as Element);
		await flush();
		w.input().value = 'hello there';
		w.$('form')?.dispatchEvent(new w.win.Event('submit', { bubbles: true, cancelable: true }));
		await flush();
		const messageCalls = () =>
			w.rec.calls.filter((c) => c.url.endsWith('/api/webchat/messages') && c.method === 'POST');
		expect(messageCalls()).toHaveLength(1);
		expect(w.list().textContent).toContain('Hello streaming answer');
		expect(readStored(w.win).conv).toBe(CONV);
		expect(readStored(w.win).token).toBe('conv-token');
		expect(messageCalls()[0]?.body.conversation_id).toBeUndefined();
		expect(messageCalls()[0]?.body.token).toBeUndefined();
		// the next message presents the conversation id and token the done frame carried
		w.input().value = 'rate it';
		w.$('form')?.dispatchEvent(new w.win.Event('submit', { bubbles: true, cancelable: true }));
		await flush();
		expect(messageCalls()).toHaveLength(2);
		expect(messageCalls()[1]?.body.conversation_id).toBe(CONV);
		expect(messageCalls()[1]?.body.token).toBe('conv-token');
		expect(w.list().textContent).toContain('How did we do?');
		const stored = readStored(w.win);
		expect(stored.messages.at(-1)).toMatchObject({
			role: 'assistant',
			text: 'How did we do?',
			csat: true,
		});
		w.dom.window.close();
	});

	it('applies retry_after_s from a core SSE error frame', async () => {
		const sse = [
			': connected',
			`event: error\ndata: ${JSON.stringify({ code: 'rate_limited', retry_after_s: 2 })}`,
			'',
		].join('\n\n');
		const w = loadWidget({
			htmlLang: 'en',
			fetch: async (url, init) => {
				if (url.endsWith('/api/webchat/sessions') && init?.method === 'POST') {
					return jsonRes(201, { session_token: 'sess-1', display: {}, csat_enabled: false });
				}
				if (url.endsWith('/api/webchat/messages')) return sseRes(sse);
				if (url.includes('/events')) return jsonRes(403, { error: { code: 'forbidden' } });
				return jsonRes(404, {});
			},
		});
		w.click(w.$('.launcher') as Element);
		await flush();
		w.input().value = 'draw a fox';
		w.$('form')?.dispatchEvent(new w.win.Event('submit', { bubbles: true, cancelable: true }));
		await flush();
		expect(w.status().textContent).toContain('2 seconds');
		expect((w.$('.send') as HTMLButtonElement).disabled).toBe(true);
		expect(readStored(w.win).pending).toMatchObject({ text: 'draw a fox' });
		w.dom.window.close();
	});

	it('keeps the pending message and its id across a core SSE unavailable error frame', async () => {
		let messagePosts = 0;
		const answered = [
			': connected',
			`event: delta\ndata: ${JSON.stringify({ text: 'Answered after retry.' })}`,
			`event: done\ndata: ${JSON.stringify({
				status: 'answered',
				conversation_id: CONV,
				token: 'conv-token',
			})}`,
			'',
		].join('\n\n');
		const w = loadWidget({
			htmlLang: 'en',
			fetch: async (url, init) => {
				if (url.endsWith('/api/webchat/sessions') && init?.method === 'POST') {
					return jsonRes(201, { session_token: 'sess-1', display: {}, csat_enabled: false });
				}
				if (url.endsWith('/api/webchat/messages') && init?.method === 'POST') {
					messagePosts += 1;
					if (messagePosts === 1) {
						const sse = [
							': connected',
							`event: error\ndata: ${JSON.stringify({ code: 'unavailable' })}`,
							'',
						].join('\n\n');
						return sseRes(sse);
					}
					return sseRes(answered);
				}
				if (url.includes('/events')) return jsonRes(403, { error: { code: 'forbidden' } });
				return jsonRes(404, {});
			},
		});
		w.click(w.$('.launcher') as Element);
		await flush();
		w.input().value = 'a slow question';
		w.$('form')?.dispatchEvent(new w.win.Event('submit', { bubbles: true, cancelable: true }));
		await flush();
		const messageCalls = () =>
			w.rec.calls.filter((c) => c.url.endsWith('/api/webchat/messages') && c.method === 'POST');
		expect(messageCalls()).toHaveLength(1);
		const firstId = messageCalls()[0]?.body.message_id;
		expect(firstId).toBeTruthy();
		expect(w.status().textContent).toContain('We could not reach the chat');
		expect(readStored(w.win).pending).toMatchObject({ text: 'a slow question', id: firstId });
		const retry = w.$('.status .retry') as HTMLButtonElement | null;
		expect(retry).not.toBeNull();
		w.click(retry as Element);
		await flush();
		expect(messageCalls()).toHaveLength(2);
		expect(messageCalls()[1]?.body.message_id).toBe(firstId);
		expect(w.list().textContent).toContain('Answered after retry.');
		w.dom.window.close();
	});

	it('keeps the pending message id across a core SSE timeout error frame', async () => {
		const sse = [': connected', `event: error\ndata: ${JSON.stringify({ code: 'timeout' })}`, ''].join(
			'\n\n',
		);
		const w = loadWidget({
			htmlLang: 'en',
			fetch: async (url, init) => {
				if (url.endsWith('/api/webchat/sessions') && init?.method === 'POST') {
					return jsonRes(201, { session_token: 'sess-1', display: {}, csat_enabled: false });
				}
				if (url.endsWith('/api/webchat/messages') && init?.method === 'POST') return sseRes(sse);
				if (url.includes('/events')) return jsonRes(403, { error: { code: 'forbidden' } });
				return jsonRes(404, {});
			},
		});
		w.click(w.$('.launcher') as Element);
		await flush();
		w.input().value = 'another slow question';
		w.$('form')?.dispatchEvent(new w.win.Event('submit', { bubbles: true, cancelable: true }));
		await flush();
		const messageCalls = () =>
			w.rec.calls.filter((c) => c.url.endsWith('/api/webchat/messages') && c.method === 'POST');
		expect(messageCalls()).toHaveLength(1);
		const firstId = messageCalls()[0]?.body.message_id;
		expect(firstId).toBeTruthy();
		expect(w.status().textContent).toContain('That took too long');
		expect(readStored(w.win).pending).toMatchObject({ text: 'another slow question', id: firstId });
		w.click(w.$('.status .retry') as Element);
		await flush();
		expect(messageCalls()).toHaveLength(2);
		expect(messageCalls()[1]?.body.message_id).toBe(firstId);
		w.dom.window.close();
	});

	it('applies retry_after_s from a surface action SSE error frame on failure', async () => {
		const surfaceFrame = JSON.stringify({
			id: 'srf_contact_card',
			kind: 'surface',
			text: '',
			surface: [
				{
					version: '1.0',
					createSurface: {
						surfaceId: 'contact_card',
						components: [
							{ id: 'root', component: 'Card', child: 'col' },
							{ id: 'col', component: 'Column', children: ['cta'] },
							{
								id: 'cta',
								component: 'Button',
								variant: 'primary',
								child: 'btn',
								action: { event: { name: 'contact_request', context: { kind: 'card' } } },
							},
							{ id: 'btn', component: 'Text', text: 'Contact us' },
						],
						dataModel: {},
					},
				},
			],
		});
		const surfaceSse = `event: message\nid: srf_contact_card\ndata: ${surfaceFrame}\n\n`;
		const errorSse = [
			': connected',
			`event: error\ndata: ${JSON.stringify({ code: 'rate_limited', retry_after_s: 2 })}`,
			'',
		].join('\n\n');
		let actionPosts = 0;
		const w = loadWidget({
			htmlLang: 'en',
			stored: activeStored(),
			fetch: async (url, init) => {
				if (url.endsWith('/api/webchat/sessions') && init?.method === 'POST') {
					return jsonRes(200, { session_token: 'sess-1', display: {}, csat_enabled: true });
				}
				if (url.endsWith('/messages') && init?.method !== 'POST')
					return jsonRes(200, { messages: [], attachments: true });
				if (url.includes('/events')) return sseRes(surfaceSse);
				if (url.endsWith('/api/webchat/messages') && init?.method === 'POST') {
					actionPosts += 1;
					return sseRes(errorSse);
				}
				return jsonRes(404, {});
			},
		});
		await flush(10);
		const button = w.shadow?.querySelector('button.a2ui-btn') as HTMLButtonElement | null;
		expect(button).not.toBeNull();
		w.click(button as Element);
		await flush();
		expect(actionPosts).toBe(1);
		expect(w.status().textContent).toContain('2 seconds');
		expect((w.$('.send') as HTMLButtonElement).disabled).toBe(true);
		expect(w.clock.pending().some((t) => t.delay === 2000)).toBe(true);
		w.clock.advance(2000);
		await flush();
		expect(w.status().textContent).toBe('');
		expect((w.$('.send') as HTMLButtonElement).disabled).toBe(false);
		w.dom.window.close();
	});

	it('maps an HTTP 524 from the proxy to the timeout message and keeps the message for retry', async () => {
		const w = loadWidget({
			htmlLang: 'en',
			fetch: async (url, init) => {
				if (url.endsWith('/api/webchat/sessions') && init?.method === 'POST') {
					return jsonRes(201, { session_token: 'sess-1', display: {}, csat_enabled: false });
				}
				if (url.endsWith('/api/webchat/messages')) {
					return {
						status: 524,
						ok: false,
						headers: headers({ 'content-type': 'text/plain' }),
						json: async () => {
							throw new Error('not json');
						},
						text: async () => 'error code: 524',
						body: null,
					};
				}
				if (url.includes('/events')) return jsonRes(403, { error: { code: 'forbidden' } });
				return jsonRes(404, {});
			},
		});
		w.click(w.$('.launcher') as Element);
		await flush();
		w.input().value = 'a slow question';
		w.$('form')?.dispatchEvent(new w.win.Event('submit', { bubbles: true, cancelable: true }));
		await flush();
		expect(w.status().textContent).toContain('That took too long');
		expect(readStored(w.win).pending).toMatchObject({ text: 'a slow question' });
		w.dom.window.close();
	});
});

describe('webchat widget slow answers', () => {
	/** A widget whose one message stays unanswered until `answer` is called. */
	async function waitingWidget(locale: string) {
		let answer: (r: MockRes) => void = () => {};
		const w = loadWidget({
			htmlLang: locale,
			fetch: async (url, init) => {
				if (url.endsWith('/api/webchat/sessions') && init?.method === 'POST') {
					return jsonRes(201, { session_token: 'sess-1', display: {}, csat_enabled: true });
				}
				if (url.endsWith('/api/webchat/messages') && init?.method === 'POST') {
					return new Promise<MockRes>((resolve) => {
						answer = resolve;
					});
				}
				return jsonRes(404, {});
			},
		});
		w.click(w.$('.launcher') as Element);
		await flush();
		w.input().value = 'a slow question';
		w.$('form')?.dispatchEvent(new w.win.Event('submit', { bubbles: true, cancelable: true }));
		await flush();
		return { w, answer: (r: MockRes) => answer(r) };
	}
	const answered = `event: delta\ndata: {"text":"Here it is."}\n\nevent: done\ndata: ${JSON.stringify({
		status: 'answered',
		conversation_id: CONV,
		token: 'conv-token',
	})}\n\n`;

	// CHAT-WAIT-1
	it('says once, after 15 s and in every locale, that it is still working', async () => {
		const seen = new Set<string>();
		for (const locale of ['en', 'nl', 'pl', 'fr', 'es', 'de', 'ar', 'he', 'zh', 'ru']) {
			const { w } = await waitingWidget(locale);
			const line = w.$('[data-waiting]') as HTMLElement;
			const live = w.$('[data-live]') as HTMLElement;
			w.clock.advance(14900);
			expect(line.hidden).toBe(true);
			w.clock.advance(200);
			expect(line.hidden).toBe(false);
			expect(line.textContent).toBeTruthy();
			expect(live.getAttribute('aria-live')).toBe('polite');
			expect(live.textContent).toBe(line.textContent);
			seen.add(line.textContent as string);
			w.dom.window.close();
		}
		expect(seen.size).toBe(10);
	});

	// CHAT-WAIT-2
	it('removes the line when the answer arrives and when sending fails', async () => {
		for (const res of [sseRes(answered), jsonRes(500, { error: { code: 'internal' } })]) {
			const { w, answer } = await waitingWidget('en');
			w.clock.advance(15100);
			const line = w.$('[data-waiting]') as HTMLElement;
			const said = line.textContent as string;
			expect(line.hidden).toBe(false);
			answer(res);
			await flush();
			expect(line.hidden).toBe(true);
			expect(w.$('[data-live]')?.textContent).not.toBe(said);
			expect(w.list().textContent).not.toContain(said);
			w.dom.window.close();
		}
	});

	it('never shows the line for an answer within 15 s', async () => {
		const { w, answer } = await waitingWidget('en');
		w.clock.advance(5000);
		answer(sseRes(answered));
		await flush();
		w.clock.advance(60000);
		expect((w.$('[data-waiting]') as HTMLElement).hidden).toBe(true);
		expect(w.list().textContent).toContain('Here it is.');
		w.dom.window.close();
	});
});

// AG-UI run consumer for the console (web presence): SSE event parsing, the A2UI surface reducer over
// ACTIVITY_SNAPSHOT (`activityType:"a2ui-surface"`, `content.a2ui_operations`), TEXT_MESSAGE_* assembly,
// RUN_ERROR/RUN_FINISHED status, and DOM-safe rendering through SurfacePreview.
import { cleanup, fireEvent, render, screen } from '@testing-library/svelte';
import { tick } from 'svelte';
import { afterEach, describe, expect, it, vi } from 'vitest';
import AguiRun from '../../src/lib/surfaces/AguiRun.svelte';
import {
	aguiSurfaces,
	applyAguiEvent,
	createAguiSseParser,
	emptyAguiState,
	parseAguiSse,
	reduceAguiEvents,
	reduceAguiSse,
	type AguiEvent,
	type AguiRunState,
} from '../../src/lib/surfaces/agui';

afterEach(cleanup);

const settle = async () => {
	await tick();
	await new Promise((resolve) => setTimeout(resolve, 0));
	await tick();
};

const envelope = (surfaceId = 'contact_card', dataModel: Record<string, unknown> = { name: 'Ada' }) => [
	{
		version: '1.0',
		createSurface: {
			surfaceId,
			catalogId: 'https://a2ui.org/specification/v1_0/catalogs/basic/catalog.json',
			components: [
				{ id: 'root', component: 'Column', children: ['title', 'name', 'cta'] },
				{ id: 'title', component: 'Text', text: 'Talk to our team' },
				{ id: 'name', component: 'Text', text: { '@path': '/name' } },
				{
					id: 'cta',
					component: 'Button',
					variant: 'primary',
					child: 'label',
					action: {
						event: {
							name: 'contact_request',
							context: { name: { '@path': '/name' }, kind: 'card' },
						},
					},
				},
				{ id: 'label', component: 'Text', text: 'Send' },
			],
			dataModel,
		},
	},
];

const surfaceSnapshot = (operations: unknown[], id = 'card'): AguiEvent => ({
	type: 'ACTIVITY_SNAPSHOT',
	messageId: `a2ui-surface-wc_1-${id}`,
	activityType: 'a2ui-surface',
	content: { a2ui_operations: operations },
	replace: true,
});

const sseFrame = (event: unknown): string => `data: ${JSON.stringify(event)}\n\n`;

function runSse(): string {
	return [
		': keep-alive',
		'event: agui',
		sseFrame({ type: 'RUN_STARTED', threadId: 'wc_1', runId: 'run-1' }),
		sseFrame({
			type: 'STATE_SNAPSHOT',
			snapshot: { threadId: 'wc_1', runId: 'run-1', state: {}, cursor: '0', actions: [] },
		}),
		sseFrame(surfaceSnapshot(envelope('contact_card', { name: 'Ada <b>Lovelace</b>' }), 'contact_card')),
		sseFrame({ type: 'TEXT_MESSAGE_START', messageId: 'msg-run-1', role: 'assistant' }),
		sseFrame({ type: 'TEXT_MESSAGE_CONTENT', messageId: 'msg-run-1', delta: 'Hello ' }),
		sseFrame({ type: 'TEXT_MESSAGE_CONTENT', messageId: 'msg-run-1', delta: 'there' }),
		sseFrame({ type: 'TEXT_MESSAGE_END', messageId: 'msg-run-1' }),
		sseFrame({ type: 'RUN_FINISHED', threadId: 'wc_1', runId: 'run-1' }),
	].join('\n');
}

describe('AG-UI SSE parsing', () => {
	it('parses data: frames and ignores comments, event names and malformed JSON', () => {
		const text = [
			': keep-alive',
			'event: message',
			'id: 7',
			sseFrame({ type: 'RUN_STARTED', threadId: 'wc_1', runId: 'r1' }),
			'data: not json\n\n',
			'data: {"noType":true}\n\n',
			'data: ["array"]\n\n',
			sseFrame({ type: 'RUN_FINISHED', threadId: 'wc_1', runId: 'r1' }),
		].join('\n');
		expect(parseAguiSse(text).map((e) => e.type)).toEqual(['RUN_STARTED', 'RUN_FINISHED']);
	});

	it('parses a stream incrementally across chunk boundaries and CRLF line endings', () => {
		const parser = createAguiSseParser();
		const body = [
			sseFrame({ type: 'RUN_STARTED', threadId: 'wc_1', runId: 'r1' }),
			sseFrame({ type: 'TEXT_MESSAGE_START', messageId: 'm1', role: 'assistant' }),
			sseFrame({ type: 'TEXT_MESSAGE_CONTENT', messageId: 'm1', delta: 'Hi' }),
			sseFrame({ type: 'RUN_FINISHED', threadId: 'wc_1', runId: 'r1' }),
		]
			.join('\n')
			.replace(/\n/g, '\r\n');
		const events: AguiEvent[] = [];
		for (let i = 0; i < body.length; i += 7) events.push(...parser.push(body.slice(i, i + 7)));
		events.push(...parser.end());
		expect(events.map((e) => e.type)).toEqual([
			'RUN_STARTED',
			'TEXT_MESSAGE_START',
			'TEXT_MESSAGE_CONTENT',
			'RUN_FINISHED',
		]);
	});
});

describe('AG-UI run reduction', () => {
	it('replays surfaces as ACTIVITY_SNAPSHOT events and assembles the assistant text', () => {
		const state = reduceAguiSse(runSse());
		expect(state.status).toBe('finished');
		expect(state.threadId).toBe('wc_1');
		expect(state.runId).toBe('run-1');
		expect(state.error).toBeNull();
		const surfaces = aguiSurfaces(state);
		expect(surfaces).toHaveLength(1);
		expect(surfaces[0]!.surfaceId).toBe('contact_card');
		expect(surfaces[0]!.dataModel).toEqual({ name: 'Ada <b>Lovelace</b>' });
		expect(surfaces[0]!.components.title!.text).toBe('Talk to our team');
		expect(state.messages).toEqual([
			{ messageId: 'msg-run-1', role: 'assistant', text: 'Hello there', done: true },
		]);
	});

	it('applies updateComponents, updateDataModel and deleteSurface snapshots to the live surface', () => {
		const state = emptyAguiState();
		reduceAguiEvents(state, [
			{ type: 'RUN_STARTED', threadId: 'wc_1', runId: 'r1' },
			surfaceSnapshot(envelope('contact_card', { name: 'Ada' })),
			surfaceSnapshot([
				{
					updateComponents: {
						surfaceId: 'contact_card',
						components: [{ id: 'title', component: 'Text', text: 'Changed' }],
					},
				},
				{ updateDataModel: { surfaceId: 'contact_card', path: '/name', value: 'Grace' } },
			]),
		]);
		expect(state.surfaces.contact_card!.components.title!.text).toBe('Changed');
		expect(state.surfaces.contact_card!.dataModel).toEqual({ name: 'Grace' });

		applyAguiEvent(state, surfaceSnapshot([{ deleteSurface: { surfaceId: 'contact_card' } }]));
		expect(state.surfaces.contact_card).toBeUndefined();
	});

	it('accepts snapshot-shaped content and ignores other activity types', () => {
		const state = emptyAguiState();
		applyAguiEvent(state, {
			type: 'ACTIVITY_SNAPSHOT',
			activityType: 'tool-call',
			content: { a2ui_operations: envelope('ignored_surface') },
		});
		expect(aguiSurfaces(state)).toHaveLength(0);

		applyAguiEvent(state, {
			type: 'ACTIVITY_SNAPSHOT',
			activityType: 'a2ui-surface',
			content: {
				snapshot: { surfaceId: 'card', operations: envelope('card', { name: 'Snap' }) },
			},
		});
		expect(state.surfaces.card!.dataModel).toEqual({ name: 'Snap' });
	});

	it('marks RUN_ERROR terminal with its protocol message and code, and RUN_FINISHED finished', () => {
		const errored = reduceAguiSse(
			[
				sseFrame({ type: 'RUN_STARTED', threadId: 'wc_1', runId: 'r1' }),
				sseFrame({ type: 'RUN_ERROR', message: 'assistant_unavailable', code: 'turn_failed' }),
			].join('\n'),
		);
		expect(errored.status).toBe('error');
		expect(errored.error).toEqual({ message: 'assistant_unavailable', code: 'turn_failed' });

		const state = emptyAguiState();
		expect(applyAguiEvent(state, { type: 'RUN_FINISHED', threadId: 'wc_2', runId: 'r2' })).toBe(true);
		expect(state.status).toBe('finished');
		expect(state.threadId).toBe('wc_2');
	});

	it('never lets untrusted envelope ids or data keys pollute Object.prototype', () => {
		const state = emptyAguiState();
		const polluted = JSON.parse('{"__proto__":{"polluted":true}}') as Record<string, unknown>;
		reduceAguiEvents(state, [
			{
				type: 'ACTIVITY_SNAPSHOT',
				activityType: 'a2ui-surface',
				content: {
					a2ui_operations: [
						{
							createSurface: {
								surfaceId: '__proto__',
								components: [{ id: '__proto__', component: 'Text', text: 'x' }],
								dataModel: polluted,
							},
						},
					],
				},
			},
			surfaceSnapshot(envelope('safe_card')),
			surfaceSnapshot([{ updateDataModel: { surfaceId: 'safe_card', data: polluted } }]),
		]);
		expect(({} as Record<string, unknown>).polluted).toBeUndefined();
		expect(Object.prototype.hasOwnProperty.call(Object.prototype, 'polluted')).toBe(false);
		expect(Object.keys(state.surfaces)).toEqual(['safe_card']);
		expect((state.surfaces.safe_card!.dataModel as Record<string, unknown>).polluted).toBeUndefined();
	});
});

describe('AguiRun component', () => {
	it('renders replayed surfaces DOM-safely and passes button actions to the page', async () => {
		const state: AguiRunState = reduceAguiSse(runSse(), emptyAguiState());
		const onAction = vi.fn();
		const { container } = render(AguiRun, { state, onAction });
		await settle();
		expect(container.querySelector('[data-testid="agui-run"]')?.getAttribute('data-status')).toBe('finished');
		expect(screen.getByText('Ada <b>Lovelace</b>')).toBeTruthy();
		expect(container.querySelector('b')).toBeNull();
		expect(container.querySelector('img')).toBeNull();
		expect(screen.getByText('Hello there')).toBeTruthy();
		const button = container.querySelector<HTMLButtonElement>('button.a2ui-btn');
		expect(button).toBeTruthy();
		await fireEvent.click(button!);
		expect(onAction).toHaveBeenCalledWith({
			surfaceId: 'contact_card',
			name: 'contact_request',
			sourceComponentId: 'cta',
			context: { name: 'Ada <b>Lovelace</b>', kind: 'card' },
			userMessage: '',
		});
	});

	it('shows a RUN_ERROR notice and renders text literals, not HTML', async () => {
		const state: AguiRunState = reduceAguiSse(
			[
				sseFrame({ type: 'RUN_STARTED', threadId: 'wc_1', runId: 'r1' }),
				sseFrame({ type: 'TEXT_MESSAGE_START', messageId: 'm1', role: 'assistant' }),
				sseFrame({
					type: 'TEXT_MESSAGE_CONTENT',
					messageId: 'm1',
					delta: '<img src=x onerror=alert(1)>',
				}),
				sseFrame({ type: 'RUN_ERROR', message: 'assistant_unavailable', code: 'turn_failed' }),
			].join('\n'),
		);
		const { container } = render(AguiRun, { state });
		await settle();
		expect(container.querySelector('[data-testid="agui-error"]')?.textContent).toContain(
			'assistant_unavailable',
		);
		expect(container.querySelector('[data-testid="agui-error"]')?.textContent).toContain('turn_failed');
		expect(screen.getByText('<img src=x onerror=alert(1)>')).toBeTruthy();
		expect(container.querySelector('img')).toBeNull();
	});
});

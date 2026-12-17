// Web presence on the staff test chat: a surface frame parsed from the conversation stream and the A2UI envelope
// reducer that turns the stored cumulative envelopes into the preview's components + data model.
import { describe, expect, it } from 'vitest';
import { chatEventOf, surfaceEventOf, toConversation } from '../../src/lib/api/http/b4';
import {
	applySurfaceEnvelopes,
	surfaceIdFromEnvelopes,
	type SurfaceState,
} from '../../src/lib/surfaces/render';
import { chatLines } from '../../src/lib/live/chat/looks';

const envelope = (surfaceId = 'contact_card', data = { name: 'Ada' }) => [
	{
		version: '1.0',
		createSurface: {
			surfaceId,
			catalogId: 'basic',
			components: [
				{ id: 'root', component: 'Column', children: ['title', 'name'] },
				{ id: 'title', component: 'Text', text: 'Talk to our team' },
				{ id: 'name', component: 'Text', text: { '@path': '/name' } },
			],
			dataModel: data,
		},
	},
];

describe('surface frames on the staff chat stream', () => {
	it('parses a kind:"surface" message frame with its stable id', () => {
		const frame = {
			event: 'message',
			data: {
				id: 'srf_contact_card',
				kind: 'surface',
				text: '',
				surface: envelope(),
				conversation_id: 'conv-1',
				at_ms: 42,
			},
		};
		const e = chatEventOf(frame, 'conv-1');
		expect(e).not.toBeNull();
		expect(e).toMatchObject({
			conversation_id: 'conv-1',
			message_id: 'srf_contact_card',
			role: 'system',
			text: '',
			kind: 'surface',
			at_ms: 42,
		});
		expect(e!.surface).toEqual(envelope());
		// a frame without an id falls back to the stable surface id
		const noId = surfaceEventOf({
			event: 'message',
			data: { kind: 'surface', surface: envelope('booking_form') },
		});
		expect(noId?.message_id).toBe('srf_booking_form');
		// ordinary message frames and other events stay untouched
		expect(
			chatEventOf({ event: 'message', data: { message_id: 'm1', role: 'agent', text: 'hi' } })?.kind,
		).toBeUndefined();
		expect(chatEventOf({ event: 'csat', data: { kind: 'surface', surface: envelope() } })).toBeNull();
	});

	it('keeps stored surfaces on the transcript shape', () => {
		const conv = toConversation(
			{
				conversation_id: 'conv-1',
				messages: [],
				surfaces: [{ surfaceId: 'contact_card', operations: envelope() }],
			},
			'conv-1',
		);
		expect(conv.surfaces).toEqual([{ surfaceId: 'contact_card', operations: envelope() }]);
	});
});

describe('surface frames stay out of the text lines', () => {
	it('chatLines skips surface events and keeps customer read ticks right', () => {
		const lines = chatLines(
			[
				{ conversation_id: 'c', message_id: 'm1', role: 'customer', text: 'hi', at_ms: 1 },
				{
					conversation_id: 'c',
					message_id: 'srf_card',
					role: 'system',
					text: '',
					at_ms: 2,
					kind: 'surface',
					surface: envelope(),
				},
				{ conversation_id: 'c', message_id: 'm2', role: 'agent', text: 'hello', at_ms: 3 },
			],
			[],
		);
		expect(lines.map((l) => l.text)).toEqual(['hi', 'hello']);
		expect(lines[0]!.status).toBe('read');
	});
});

describe('A2UI envelope reducer', () => {
	it('builds a surface from createSurface and applies updates + delete', () => {
		const surfaces: Record<string, SurfaceState> = {};
		expect(applySurfaceEnvelopes(surfaces, envelope())).toBe(true);
		expect(surfaceIdFromEnvelopes(envelope('contact_card'))).toBe('contact_card');
		expect(surfaces.contact_card!.dataModel).toEqual({ name: 'Ada' });
		expect(surfaces.contact_card!.components.title!.text).toBe('Talk to our team');

		applySurfaceEnvelopes(surfaces, [
			{
				updateComponents: {
					surfaceId: 'contact_card',
					components: [{ id: 'title', component: 'Text', text: 'Changed' }],
				},
			},
			{ updateDataModel: { surfaceId: 'contact_card', path: '/name', value: 'Grace' } },
		]);
		expect(surfaces.contact_card!.components.title!.text).toBe('Changed');
		expect(surfaces.contact_card!.dataModel).toEqual({ name: 'Grace' });

		applySurfaceEnvelopes(surfaces, [{ deleteSurface: { surfaceId: 'contact_card' } }]);
		expect(surfaces.contact_card).toBeUndefined();
	});
});

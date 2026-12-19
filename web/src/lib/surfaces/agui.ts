// AG-UI 1.0 run consumer for the console (web presence): parse the SSE stream of
// `POST /api/webchat/conversations/{id}/agui` (every `data:` frame is one AG-UI event JSON object; the type is the
// `type` field, never the SSE event name) and reduce it to surfaces, assistant text, errors and run status.
//
// Surfaces replay as `ACTIVITY_SNAPSHOT` events with `activityType: "a2ui-surface"` and `content.a2ui_operations`
// (the cumulative A2UI 1.0 envelope list, base first) before any text. They are applied with the same reducer and
// DOM-safe renderer as `kind:"surface"` frames (`applySurfaceEnvelopes` + `SurfacePreview`), so nothing here parses
// HTML or trusts markup: text message deltas are plain strings rendered through Svelte text.
import type { JsonObject } from './template';
import { isObject } from './template';
import { applySurfaceEnvelopes, type SurfaceState } from './render';

export interface AguiEvent extends JsonObject {
	type: string;
}

export interface AguiTextMessage {
	messageId: string;
	role: string;
	text: string;
	done: boolean;
}

export interface AguiError {
	message: string;
	code?: string;
}

export type AguiStatus = 'idle' | 'running' | 'finished' | 'error';

/** One run's reduced state: surfaces by surfaceId, assistant text messages, error and terminal status. */
export interface AguiRunState {
	threadId: string;
	runId: string;
	status: AguiStatus;
	surfaces: Record<string, SurfaceState>;
	messages: AguiTextMessage[];
	error: AguiError | null;
}

export function emptyAguiState(): AguiRunState {
	return {
		threadId: '',
		runId: '',
		status: 'idle',
		surfaces: {},
		messages: [],
		error: null,
	};
}

/** Validate a parsed JSON value as an AG-UI event: an object with a non-empty string `type`. */
export function parseAguiEvent(value: unknown): AguiEvent | null {
	if (!isObject(value)) return null;
	const type = value.type;
	if (typeof type !== 'string' || !type) return null;
	return value as AguiEvent;
}

/** Parse one `data:` payload; malformed JSON or a non-event object is ignored (returns null). */
export function parseAguiEventJson(text: string): AguiEvent | null {
	const trimmed = text.trim();
	if (!trimmed) return null;
	try {
		return parseAguiEvent(JSON.parse(trimmed));
	} catch {
		return null;
	}
}

export interface AguiSseParser {
	/** Feed the next chunk of the text/event-stream body; returns the events completed by this chunk. */
	push(chunk: string): AguiEvent[];
	/** Flush a trailing block at end of stream. */
	end(): AguiEvent[];
}

/**
 * Incremental SSE parser: `data:` lines are joined per blank-line-separated block and parsed as one AG-UI event;
 * comment lines (`: keep-alive`) and non-data fields (`event:`, `id:`, `retry:` — the AG-UI type lives in the JSON)
 * are ignored. Malformed blocks are dropped, never thrown.
 */
export function createAguiSseParser(): AguiSseParser {
	let buffer = '';
	let data: string[] = [];

	const dispatch = (out: AguiEvent[]): void => {
		if (!data.length) return;
		const payload = data.join('\n');
		data = [];
		const event = parseAguiEventJson(payload);
		if (event) out.push(event);
	};

	const line = (text: string, out: AguiEvent[]): void => {
		if (text === '') {
			dispatch(out);
			return;
		}
		if (text.startsWith(':')) return;
		const at = text.indexOf(':');
		const field = at < 0 ? text : text.slice(0, at);
		if (field !== 'data') return;
		let value = at < 0 ? '' : text.slice(at + 1);
		if (value.startsWith(' ')) value = value.slice(1);
		data.push(value);
	};

	return {
		push(chunk: string): AguiEvent[] {
			const out: AguiEvent[] = [];
			// Normalise CRLF once the pair is complete (a lone trailing CR stays buffered for the next chunk).
			buffer = (buffer + chunk).replace(/\r\n/g, '\n');
			for (;;) {
				const nl = buffer.indexOf('\n');
				if (nl < 0) break;
				const text = buffer.slice(0, nl);
				buffer = buffer.slice(nl + 1);
				line(text, out);
			}
			return out;
		},
		end(): AguiEvent[] {
			const out: AguiEvent[] = [];
			if (buffer) {
				const text = buffer.replace(/\r$/, '');
				buffer = '';
				line(text, out);
			}
			dispatch(out);
			return out;
		},
	};
}

/** Parse a complete AG-UI SSE body (tests, cached transcripts). */
export function parseAguiSse(text: string): AguiEvent[] {
	const parser = createAguiSseParser();
	return [...parser.push(text), ...parser.end()];
}

/** The A2UI envelope list carried by an `a2ui-surface` ACTIVITY_SNAPSHOT, or null for any other event. */
function snapshotEnvelopes(event: AguiEvent): unknown[] | null {
	if (event.activityType !== 'a2ui-surface') return null;
	const content = event.content;
	if (Array.isArray(content)) return content;
	if (!isObject(content)) return null;
	const ops = content.a2ui_operations;
	if (Array.isArray(ops)) return ops;
	if (isObject(ops) && Array.isArray(ops.operations)) return ops.operations;
	if (isObject(content.snapshot) && Array.isArray(content.snapshot.operations)) {
		return content.snapshot.operations;
	}
	if (Array.isArray(content.operations)) return content.operations;
	return null;
}

function textMessage(state: AguiRunState, id: string, role = 'assistant'): AguiTextMessage {
	let message = state.messages.find((m) => m.messageId === id);
	if (!message) {
		message = { messageId: id, role, text: '', done: false };
		state.messages.push(message);
	}
	return message;
}

/**
 * Apply one AG-UI event to `state` in place (Svelte `$state` friendly). Returns true when the UI state changed.
 * Unknown event types and malformed payloads are ignored.
 */
export function applyAguiEvent(state: AguiRunState, event: AguiEvent): boolean {
	switch (event.type) {
		case 'RUN_STARTED': {
			if (typeof event.threadId === 'string' && event.threadId) state.threadId = event.threadId;
			if (typeof event.runId === 'string' && event.runId) state.runId = event.runId;
			state.status = 'running';
			state.error = null;
			return true;
		}
		case 'STATE_SNAPSHOT': {
			let changed = false;
			if (typeof event.threadId === 'string' && event.threadId && event.threadId !== state.threadId) {
				state.threadId = event.threadId;
				changed = true;
			}
			if (typeof event.runId === 'string' && event.runId && event.runId !== state.runId) {
				state.runId = event.runId;
				changed = true;
			}
			return changed;
		}
		case 'ACTIVITY_SNAPSHOT': {
			const envelopes = snapshotEnvelopes(event);
			if (!envelopes || envelopes.length === 0) return false;
			return applySurfaceEnvelopes(state.surfaces, envelopes);
		}
		case 'TEXT_MESSAGE_START': {
			const id = typeof event.messageId === 'string' ? event.messageId : '';
			if (!id) return false;
			const role = typeof event.role === 'string' && event.role.trim() ? event.role.trim() : 'assistant';
			const message = textMessage(state, id, role);
			message.role = role;
			message.text = '';
			message.done = false;
			return true;
		}
		case 'TEXT_MESSAGE_CONTENT': {
			const id = typeof event.messageId === 'string' ? event.messageId : '';
			const delta = typeof event.delta === 'string' ? event.delta : '';
			if (!id || !delta) return false;
			textMessage(state, id).text += delta;
			return true;
		}
		case 'TEXT_MESSAGE_END': {
			const id = typeof event.messageId === 'string' ? event.messageId : '';
			if (!id) return false;
			textMessage(state, id).done = true;
			return true;
		}
		case 'RUN_ERROR': {
			const message =
				typeof event.message === 'string' && event.message.trim() ? event.message : 'The run failed.';
			const code = typeof event.code === 'string' && event.code ? event.code : undefined;
			state.error = code ? { message, code } : { message };
			state.status = 'error';
			return true;
		}
		case 'RUN_FINISHED': {
			if (typeof event.threadId === 'string' && event.threadId) state.threadId = event.threadId;
			if (typeof event.runId === 'string' && event.runId) state.runId = event.runId;
			state.status = 'finished';
			return true;
		}
		default:
			return false;
	}
}

/** Reduce a list of AG-UI events into `state`; returns the same state object. */
export function reduceAguiEvents(state: AguiRunState, events: readonly AguiEvent[]): AguiRunState {
	for (const event of events) applyAguiEvent(state, event);
	return state;
}

/** Parse an AG-UI SSE body and reduce it in one step. */
export function reduceAguiSse(text: string, state: AguiRunState = emptyAguiState()): AguiRunState {
	return reduceAguiEvents(state, parseAguiSse(text));
}

/** The current surfaces, in insertion order, for rendering with `SurfacePreview`. */
export function aguiSurfaces(state: AguiRunState): SurfaceState[] {
	return Object.values(state.surfaces);
}

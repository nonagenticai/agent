// TLS services page logic: draft <-> contract DTOs, closed settings, write-only token preservation and probe states.
import { ApiError } from '$lib/api/errors';
import type {
	ServiceErrorField,
	ServiceSource,
	ServiceTestIn,
	ServiceView,
	ServiceWrite,
} from '$lib/api/types/services';
import {
	PROVIDER_SUGGESTIONS,
	hasSettings,
	sendsFormat,
	supportsModel,
	supportsProvider,
	type ServiceSpec,
} from '$lib/services/catalogue';

export interface ServiceDraft {
	provider: string;
	api_format: string;
	destination_url: string;
	model: string;
	token: string;
	settings: Record<string, string>;
}

/** The row a missing catalogue entry renders as: `unconfigured` for model services, `standard_dependency` for strata. */
export function absentView(spec: ServiceSpec): ServiceView {
	return {
		service: spec.key,
		source: spec.absent_behavior,
		destination_url: null,
		provider: null,
		api_format: null,
		model: null,
		token_present: false,
		settings: {},
	};
}

/** Seed the editable draft from a read (the token input always starts blank; the token is write-only). */
export function draftFromView(view: ServiceView, spec: ServiceSpec): ServiceDraft {
	const api_format = view.api_format ?? spec.default_model_format ?? spec.formats[0] ?? '';
	const defaultModel = api_format === spec.default_model_format ? (spec.default_model ?? '') : '';
	const settings: Record<string, string> = {};
	for (const key of Object.keys(spec.settings_schema)) {
		const raw = view.settings?.[key];
		settings[key] = raw === null || raw === undefined ? '' : String(raw);
	}
	return {
		provider: view.provider ?? '',
		api_format,
		destination_url: view.destination_url ?? '',
		model: view.model ?? defaultModel,
		token: '',
		settings,
	};
}

const FIELD_LABEL: Record<string, string> = {
	provider: 'Provider',
	api_format: 'Format',
	destination_url: 'Destination URL',
	model: 'Model',
	token: 'Token',
};

const hasText = (draft: ServiceDraft, field: string): boolean => {
	if (field === 'token') return draft.token.trim() !== '';
	return (draft[field as keyof ServiceDraft] as string).trim() !== '';
};

function settingsError(spec: ServiceSpec, draft: ServiceDraft): string | null {
	for (const [key, prop] of Object.entries(spec.settings_schema)) {
		const raw = draft.settings[key]?.trim() ?? '';
		if (raw === '') continue;
		if (prop.type === 'integer') {
			if (!/^-?\d+$/.test(raw)) return `${key} must be an integer.`;
			const n = Number(raw);
			if (prop.minimum !== undefined && n < prop.minimum) return `${key} must be at least ${prop.minimum}.`;
		} else {
			if (prop.minLength !== undefined && raw.length < prop.minLength)
				return `${key} must be at least ${prop.minLength} characters.`;
			if (prop.maxLength !== undefined && raw.length > prop.maxLength)
				return `${key} must be at most ${prop.maxLength} characters.`;
		}
	}
	return null;
}

/** The closed settings object for a draft: only schema keys are read; blank values are omitted. */
export function settingsPayload(spec: ServiceSpec, draft: ServiceDraft): Record<string, unknown> {
	const out: Record<string, unknown> = {};
	for (const [key, prop] of Object.entries(spec.settings_schema)) {
		const raw = draft.settings[key]?.trim() ?? '';
		if (raw === '') continue;
		if (prop.type === 'integer') {
			out[key] = /^-?\d+$/.test(raw) ? Number(raw) : raw;
		} else {
			out[key] = raw;
		}
	}
	return out;
}

export interface WriteOptions {
	/** Whether a token is already stored (`ServiceView.token_present`). */
	tokenPresent?: boolean;
	/** `clear_token: true` deletes the stored token (never combined with a non-blank token). */
	clearToken?: boolean;
}

export interface BuiltBody<T> {
	body: T | null;
	error: string | null;
}

/**
 * Build the contract `ServiceWrite` for one row. Blank/omitted token preserves the stored token. A required token
 * must be supplied on a first save. Strata rows are optional overrides and need destination_url or token.
 */
export function buildWriteBody(
	spec: ServiceSpec,
	draft: ServiceDraft,
	opts: WriteOptions = {},
): BuiltBody<ServiceWrite> {
	const token = draft.token.trim();
	if (opts.clearToken && token !== '') {
		return { body: null, error: 'Cannot clear the stored token and enter a new one.' };
	}
	if (spec.required_any_of.length > 0 && !spec.required_any_of.some((f) => hasText(draft, f))) {
		return { body: null, error: 'Enter a destination URL or token to override the standard dependency.' };
	}
	for (const field of spec.required_fields) {
		if (field === 'token') {
			if (!opts.tokenPresent && token === '') return { body: null, error: 'Token is required.' };
			continue;
		}
		if (field === 'model' && decisionDefaultModel(spec, draft) !== null) continue;
		if (!hasText(draft, field)) return { body: null, error: `${FIELD_LABEL[field] ?? field} is required.` };
	}
	const badSetting = settingsError(spec, draft);
	if (badSetting) return { body: null, error: badSetting };

	const body: ServiceWrite = {};
	if (supportsProvider(spec)) body.provider = draft.provider.trim();
	if (sendsFormat(spec)) body.api_format = draft.api_format.trim();
	const url = draft.destination_url.trim();
	if (url !== '' || !spec.optional_fields.includes('destination_url')) body.destination_url = url;
	if (supportsModel(spec)) {
		const model = decisionDefaultModel(spec, draft) ?? draft.model.trim();
		body.model = model;
	}
	if (token !== '') body.token = draft.token;
	if (opts.clearToken) body.clear_token = true;
	body.settings = settingsPayload(spec, draft);
	return { body, error: null };
}

/** The contract's default model: `decision_model` + `systemone_jev` defaults to `jev-latest` when blank. */
function decisionDefaultModel(spec: ServiceSpec, draft: ServiceDraft): string | null {
	if (spec.key !== 'decision_model' || draft.api_format !== spec.default_model_format) return null;
	return draft.model.trim() !== '' ? null : (spec.default_model ?? 'jev-latest');
}

/** Build the optional `ServiceTestIn` draft overrides; undefined when nothing was typed (probe the stored row). */
export function buildProbeBody(spec: ServiceSpec, draft: ServiceDraft): ServiceTestIn | undefined {
	const body: ServiceTestIn = {};
	const url = draft.destination_url.trim();
	if (url !== '') body.destination_url = url;
	if (supportsProvider(spec)) {
		const provider = draft.provider.trim();
		if (provider !== '') body.provider = provider;
	}
	if (sendsFormat(spec)) {
		const format = draft.api_format.trim();
		if (format !== '') body.api_format = format;
	}
	if (supportsModel(spec)) {
		const model = draft.model.trim();
		if (model !== '') body.model = model;
	}
	if (draft.token.trim() !== '') body.token = draft.token;
	if (hasSettings(spec)) {
		const settings = settingsPayload(spec, draft);
		if (Object.keys(settings).length > 0) body.settings = settings;
	}
	return Object.keys(body).length > 0 ? body : undefined;
}

/** A provider select's options and whether it accepts a typed name: closed values win, else suggestions + custom. */
export function providerOptions(spec: ServiceSpec): { options: readonly string[]; allowCustom: boolean } {
	const closed = spec.closed_field_values.provider;
	if (closed) return { options: closed, allowCustom: false };
	return { options: PROVIDER_SUGGESTIONS, allowCustom: true };
}

/** The strata row's optional-override note; model services have no default/fallback copy. */
export function strataNote(source: ServiceSource): string {
	if (source === 'tenant')
		return 'Optional override active. Clear removes it and returns to the standard dependency.';
	if (source === 'standard_dependency')
		return 'Optional override: leave both fields blank to keep using the standard dependency.';
	return 'Optional override: set a destination URL or token.';
}

/** `ApiError` (with any contract field `errors`) as one line for the row. */
export function errorText(e: unknown): string {
	if (e instanceof ApiError) {
		const raw = e.details.errors ?? e.details.fields;
		const fields = Array.isArray(raw) ? (raw as Partial<ServiceErrorField>[]) : [];
		const parts = fields
			.filter((f) => f && typeof f.field === 'string')
			.map((f) => `${f.field}: ${f.code ?? 'invalid'}${f.detail ? ` — ${f.detail}` : ''}`);
		return `${e.message} (${e.code})${parts.length ? ` — ${parts.join('; ')}` : ''}`;
	}
	return e instanceof Error ? e.message : String(e);
}

/** Look up a returned view by key (catalogue list order is not assumed by the page renderer). */
export function viewFor(views: readonly ServiceView[], spec: ServiceSpec): ServiceView {
	return views.find((v) => v.service === spec.key) ?? absentView(spec);
}

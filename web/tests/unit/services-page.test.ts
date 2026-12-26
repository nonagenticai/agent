// Tenant services contract v1: the /admin/services page (four groups in catalogue order), row DTO builders, token
// preservation/clear semantics, closed settings and probe states. Pure logic + page/row component tests.
import { readFileSync } from 'node:fs';
import { cleanup, fireEvent, render, screen, within } from '@testing-library/svelte';
import { tick } from 'svelte';
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';

const api = vi.hoisted(() => ({
	servicesList: vi.fn(),
	serviceGet: vi.fn(),
	serviceSave: vi.fn(),
	serviceDelete: vi.fn(),
	serviceTest: vi.fn(),
}));
vi.mock('$lib/app.svelte', () => ({ api: () => api }));

import ServicesPage from '../../src/routes/admin/services/+page.svelte';
import ServiceRow from '../../src/routes/admin/services/ServiceRow.svelte';
import {
	buildProbeBody,
	buildWriteBody,
	draftFromView,
	errorText,
	providerOptions,
	settingsPayload,
	strataNote,
	viewFor,
} from '../../src/routes/admin/services/logic';
import {
	PROBE_STATES,
	SERVICE_KEYS,
	type ServiceKey,
	type ServiceProbeOut,
	type ServiceView,
} from '../../src/lib/api/types/services';
import {
	PROBE_STATE_INFO,
	SERVICE_GROUPS,
	SERVICE_SPEC_BY_KEY,
	SERVICE_SPECS,
	sendsFormat,
	supportsModel,
	supportsProvider,
} from '../../src/lib/services/catalogue';
import { ApiError } from '../../src/lib/api/errors';
import { errorOf } from '../../src/lib/api/http-client';
import { session } from '../../src/lib/auth/session.svelte';
import type { Me } from '../../src/lib/api/types/core';

const ADMIN: Me = {
	sub: 'u-1',
	actor: 'u-1',
	display_name: 'Admin One',
	super_admin: false,
	tenant: { id: '00000000-0000-7000-8000-000000000001', name: 'Tenant', status: 'active' },
	active_tenant: '00000000-0000-7000-8000-000000000001',
	roles: ['tenant_admin'],
	effective_roles: ['tenant_admin'],
	view_as: null,
};

const baseViews = (overrides: Partial<Record<ServiceKey, Partial<ServiceView>>> = {}): ServiceView[] =>
	SERVICE_KEYS.map((key) => ({
		service: key,
		source: key === 'strata_rag' || key === 'strata_ingest' ? 'standard_dependency' : 'unconfigured',
		destination_url: null,
		provider: null,
		api_format: null,
		model: null,
		token_present: false,
		settings: {},
		...overrides[key],
	}));

const settle = async () => {
	await tick();
	await new Promise((r) => setTimeout(r, 0));
	await tick();
};

beforeEach(() => {
	session.set({ sub: 'u-1', name: 'Admin One' }, ADMIN);
});
afterEach(() => {
	cleanup();
	session.set(null, null);
	vi.clearAllMocks();
});

describe('catalogue contract sync', () => {
	it('matches docs/contracts/tenant-services/v1/catalogue.json for keys, order, formats, groups and settings', () => {
		const raw = readFileSync('../docs/contracts/tenant-services/v1/catalogue.json', 'utf8');
		const contract = JSON.parse(raw) as {
			services: {
				key: string;
				label: string;
				group: string;
				formats: string[];
				provider_label: string | null;
				required_fields: string[];
				optional_fields: string[];
				required_any_of: string[];
				closed_field_values: Record<string, string[]>;
				settings_schema: { properties?: Record<string, Record<string, unknown>> };
				default_model: string | null;
				default_model_format: string | null;
				absent_behavior: string;
				strata_standard_dependency: boolean;
				slot_sync: { owner: string; slot: string } | null;
			}[];
			probe_state_definitions: Record<string, string>;
		};
		expect(SERVICE_KEYS).toEqual(contract.services.map((s) => s.key));
		expect(SERVICE_SPECS.map((s) => s.key)).toEqual(SERVICE_KEYS);
		expect(SERVICE_GROUPS.flatMap((g) => [...g.keys])).toEqual(SERVICE_KEYS);
		for (const cs of contract.services) {
			const spec = SERVICE_SPEC_BY_KEY[cs.key as ServiceKey];
			expect(spec, cs.key).toBeTruthy();
			expect(spec.label, cs.key).toBe(cs.label);
			expect(spec.formats, cs.key).toEqual(cs.formats);
			expect(spec.provider_label, cs.key).toBe(cs.provider_label);
			expect(spec.required_fields, cs.key).toEqual(cs.required_fields);
			expect(spec.optional_fields, cs.key).toEqual(cs.optional_fields);
			expect(spec.required_any_of, cs.key).toEqual(cs.required_any_of);
			expect(spec.closed_field_values, cs.key).toEqual(cs.closed_field_values);
			expect(spec.default_model, cs.key).toBe(cs.default_model);
			expect(spec.default_model_format, cs.key).toBe(cs.default_model_format);
			expect(spec.absent_behavior, cs.key).toBe(cs.absent_behavior);
			expect(spec.strata_standard_dependency, cs.key).toBe(cs.strata_standard_dependency);
			expect(spec.slot_sync, cs.key).toEqual(cs.slot_sync);
			const contractGroup =
				cs.group === 'llm'
					? 'llm'
					: cs.group === 'decision'
						? 'decision'
						: cs.group === 'strata'
							? 'data'
							: 'models';
			expect(spec.group, cs.key).toBe(contractGroup);
			const props: Record<string, unknown> = {};
			for (const [k, v] of Object.entries(cs.settings_schema.properties ?? {})) {
				props[k] = Object.fromEntries(
					Object.entries(v).filter(([f]) => ['type', 'minimum', 'minLength', 'maxLength'].includes(f)),
				);
			}
			expect(spec.settings_schema, cs.key).toEqual(props);
		}
		expect([...PROBE_STATES].sort()).toEqual(Object.keys(contract.probe_state_definitions).sort());
		for (const state of PROBE_STATES)
			expect(PROBE_STATE_INFO[state].description).toBe(contract.probe_state_definitions[state]);
	});
});

describe('groups and capability helpers', () => {
	it('renders four groups in catalogue order with strata last', () => {
		expect(SERVICE_GROUPS.map((g) => g.label)).toEqual([
			'LLM tiers',
			'Decision model',
			'Models',
			'Data plane',
		]);
		expect([...SERVICE_GROUPS[0]!.keys]).toEqual(['llm_small', 'llm_medium', 'llm_large', 'gate_judge']);
		expect([...SERVICE_GROUPS[1]!.keys]).toEqual(['decision_model']);
		expect([...SERVICE_GROUPS[3]!.keys]).toEqual(['strata_rag', 'strata_ingest']);
		expect([...SERVICE_GROUPS[2]!.keys]).toContain('media_discovery');
		expect(SERVICE_GROUPS.flatMap((g) => [...g.keys])).toEqual([...SERVICE_KEYS]);
	});
	it('includes media_discovery in the canonical catalogue and the Models group (TSA3.5.1)', () => {
		expect(SERVICE_KEYS).toContain('media_discovery');
		const spec = SERVICE_SPEC_BY_KEY.media_discovery;
		expect(spec).toBeTruthy();
		expect(spec.label).toBe('Media discovery');
		expect(spec.group).toBe('models');
		expect(spec.contract_group).toBe('media');
		expect([...spec.formats]).toEqual(['native']);
		expect([...spec.required_fields]).toEqual(['destination_url', 'token']);
		expect(spec.absent_behavior).toBe('unconfigured');
		expect(spec.slot_sync).toBeNull();
		expect(viewFor([], spec).source).toBe('unconfigured');
		expect([...SERVICE_GROUPS.find((g) => g.id === 'models')!.keys]).toContain('media_discovery');
	});
	it('only LLM/decision/video_gen carry a provider; format/model apply per catalogue fields', () => {
		expect(supportsProvider(SERVICE_SPEC_BY_KEY.llm_small)).toBe(true);
		expect(supportsProvider(SERVICE_SPEC_BY_KEY.video_gen)).toBe(true);
		expect(supportsProvider(SERVICE_SPEC_BY_KEY.embedding)).toBe(false);
		expect(supportsProvider(SERVICE_SPEC_BY_KEY.strata_rag)).toBe(false);
		expect(sendsFormat(SERVICE_SPEC_BY_KEY.llm_small)).toBe(true);
		expect(sendsFormat(SERVICE_SPEC_BY_KEY.decision_model)).toBe(true);
		expect(sendsFormat(SERVICE_SPEC_BY_KEY.jeveration)).toBe(true);
		expect(sendsFormat(SERVICE_SPEC_BY_KEY.embedding)).toBe(false);
		expect(supportsModel(SERVICE_SPEC_BY_KEY.embedding)).toBe(true);
		expect(supportsModel(SERVICE_SPEC_BY_KEY.docling)).toBe(false);
		expect(supportsModel(SERVICE_SPEC_BY_KEY.strata_ingest)).toBe(false);
		expect(providerOptions(SERVICE_SPEC_BY_KEY.video_gen)).toEqual({
			options: ['kling', 'runway', 'veo', 'sora', 'seedance'],
			allowCustom: false,
		});
		expect(providerOptions(SERVICE_SPEC_BY_KEY.llm_small).allowCustom).toBe(true);
	});
	it('closed settings: only embedding.dimensions, tts.voice/language and image_gen.size', () => {
		expect(Object.keys(SERVICE_SPEC_BY_KEY.embedding.settings_schema)).toEqual(['dimensions']);
		expect(Object.keys(SERVICE_SPEC_BY_KEY.tts.settings_schema).sort()).toEqual(['language', 'voice']);
		expect(Object.keys(SERVICE_SPEC_BY_KEY.image_gen.settings_schema)).toEqual(['size']);
		expect(Object.keys(SERVICE_SPEC_BY_KEY.llm_small.settings_schema)).toEqual([]);
	});
	it('absentView/viewFor default by absent_behavior and keep token_present only', () => {
		const views = baseViews({ llm_small: { source: 'tenant', token_present: true } });
		expect(viewFor(views, SERVICE_SPEC_BY_KEY.llm_small).source).toBe('tenant');
		expect(viewFor([], SERVICE_SPEC_BY_KEY.llm_small).source).toBe('unconfigured');
		expect(viewFor([], SERVICE_SPEC_BY_KEY.strata_rag).source).toBe('standard_dependency');
		expect(viewFor([], SERVICE_SPEC_BY_KEY.strata_ingest).source).toBe('standard_dependency');
	});
});

describe('draft -> DTO builders', () => {
	it('blank token preserves: omitted from ServiceWrite when token_present is true', () => {
		const spec = SERVICE_SPEC_BY_KEY.llm_small;
		const draft = {
			...draftFromView(
				{
					service: 'llm_small',
					source: 'tenant',
					destination_url: 'https://api.example/v1',
					provider: 'acme',
					api_format: 'openai_chat',
					model: 'model-a',
					token_present: true,
					settings: {},
				},
				spec,
			),
		};
		const { body, error } = buildWriteBody(spec, draft, { tokenPresent: true });
		expect(error).toBeNull();
		expect(body).toEqual({
			provider: 'acme',
			api_format: 'openai_chat',
			destination_url: 'https://api.example/v1',
			model: 'model-a',
			settings: {},
		});
		expect(body).not.toHaveProperty('token');
		expect(body).not.toHaveProperty('clear_token');
	});
	it('a first save of a token-required service needs a non-blank token', () => {
		const spec = SERVICE_SPEC_BY_KEY.llm_small;
		const draft = draftFromView(baseViews()[0]!, spec);
		expect(buildWriteBody(spec, draft).error).toBe('Provider is required.');
		const full = buildWriteBody(
			spec,
			{ ...draft, provider: 'acme', model: 'm', destination_url: 'https://x' },
			{ tokenPresent: false },
		);
		expect(full.error).toBe('Token is required.');
		const withToken = buildWriteBody(
			spec,
			{ ...draft, provider: 'acme', model: 'm', destination_url: 'https://x', token: 'tok-secret' },
			{ tokenPresent: false },
		);
		expect(withToken.error).toBeNull();
		expect(withToken.body?.token).toBe('tok-secret');
	});
	it('clear_token cannot be combined with a non-blank token', () => {
		const spec = SERVICE_SPEC_BY_KEY.unlimited_svg;
		const draft = {
			provider: '',
			api_format: '/api/svg',
			destination_url: 'https://svg.example',
			model: '',
			token: 'tok',
			settings: {},
		};
		expect(buildWriteBody(spec, draft, { clearToken: true }).error).toBe(
			'Cannot clear the stored token and enter a new one.',
		);
		const cleared = buildWriteBody(spec, { ...draft, token: '' }, { clearToken: true });
		expect(cleared.error).toBeNull();
		expect(cleared.body).toMatchObject({ destination_url: 'https://svg.example', clear_token: true });
		expect(cleared.body).not.toHaveProperty('token');
	});
	it('embedding sends only destination/model/token/closed settings (no provider/api_format; unknown setting dropped)', () => {
		const spec = SERVICE_SPEC_BY_KEY.embedding;
		const draft = {
			provider: 'ignored',
			api_format: 'openai_embeddings',
			destination_url: 'https://embed.example/v1',
			model: 'embed-1',
			token: 'tok',
			settings: { dimensions: '1024', hack: 'nope' },
		};
		expect(settingsPayload(spec, draft)).toEqual({ dimensions: 1024 });
		expect(buildWriteBody(spec, draft).body).toEqual({
			destination_url: 'https://embed.example/v1',
			model: 'embed-1',
			token: 'tok',
			settings: { dimensions: 1024 },
		});
		expect(buildWriteBody(spec, { ...draft, settings: { dimensions: '0' } }).error).toBe(
			'dimensions must be at least 1.',
		);
	});
	it('tts and image_gen closed settings: blank omitted, integer parsed, string limits checked', () => {
		const tts = SERVICE_SPEC_BY_KEY.tts;
		const base = {
			provider: '',
			api_format: '/api/tts/synthesize',
			destination_url: 'https://tts.example',
			model: 'voice-1',
			token: 'tok',
			settings: { voice: 'alloy', language: '' },
		};
		expect(buildWriteBody(tts, base).body).toEqual({
			destination_url: 'https://tts.example',
			model: 'voice-1',
			token: 'tok',
			settings: { voice: 'alloy' },
		});
		expect(buildWriteBody(tts, { ...base, settings: { voice: 'x'.repeat(201) } }).error).toBe(
			'voice must be at most 200 characters.',
		);
		const image = SERVICE_SPEC_BY_KEY.image_gen;
		const imageDraft = {
			provider: '',
			api_format: '/v1/images/generations',
			destination_url: 'https://img.example',
			model: 'img-1',
			token: '',
			settings: { size: '1024x1024' },
		};
		expect(buildWriteBody(image, imageDraft).error).toBeNull();
		expect(buildWriteBody(image, imageDraft).body).not.toHaveProperty('token');
	});
	it('decision_model defaults model to jev-latest for systemone_jev when blank', () => {
		const spec = SERVICE_SPEC_BY_KEY.decision_model;
		const draft = {
			provider: 'systemone',
			api_format: 'systemone_jev',
			destination_url: 'https://systemone.example',
			model: '',
			token: 'tok',
			settings: {},
		};
		const { body, error } = buildWriteBody(spec, draft);
		expect(error).toBeNull();
		expect(body).toMatchObject({ api_format: 'systemone_jev', model: 'jev-latest' });
		expect(draftFromView(baseViews()[3]!, spec)).toMatchObject({
			api_format: 'systemone_jev',
			model: 'jev-latest',
		});
	});
	it('strata overrides: required_any_of destination_url or token; blank fields omitted', () => {
		const spec = SERVICE_SPEC_BY_KEY.strata_rag;
		const blank = draftFromView(baseViews()[16]!, spec);
		expect(blank.api_format).toBe('native');
		expect(buildWriteBody(spec, blank).error).toBe(
			'Enter a destination URL or token to override the standard dependency.',
		);
		const urlOnly = buildWriteBody(spec, { ...blank, destination_url: 'https://strata.internal' });
		expect(urlOnly.error).toBeNull();
		expect(urlOnly.body).toEqual({
			destination_url: 'https://strata.internal',
			settings: {},
		});
		const tokenOnly = buildWriteBody(spec, { ...blank, token: 'override-tok' });
		expect(tokenOnly.error).toBeNull();
		expect(tokenOnly.body).toEqual({ token: 'override-tok', settings: {} });
		expect(strataNote('standard_dependency')).toMatch(/optional override/i);
		expect(strataNote('tenant')).toMatch(/optional override/i);
	});
	it('test body carries only non-blank draft overrides (draft token never persisted by the client)', () => {
		const spec = SERVICE_SPEC_BY_KEY.llm_small;
		const draft = {
			provider: 'acme',
			api_format: 'openai_chat',
			destination_url: 'https://draft.example/v1',
			model: '',
			token: 'draft-secret',
			settings: {},
		};
		expect(buildProbeBody(spec, { ...draft, provider: '', destination_url: '', token: '' })).toEqual({
			api_format: 'openai_chat',
		});
		expect(buildProbeBody(spec, draft)).toEqual({
			destination_url: 'https://draft.example/v1',
			provider: 'acme',
			api_format: 'openai_chat',
			token: 'draft-secret',
		});
		const strata = SERVICE_SPEC_BY_KEY.strata_rag;
		expect(buildProbeBody(strata, draftFromView(baseViews()[16]!, strata))).toBeUndefined();
		expect(buildProbeBody(strata, { ...blankStrata(), token: 'draft' })).toEqual({ token: 'draft' });
		const embedding = SERVICE_SPEC_BY_KEY.embedding;
		expect(
			buildProbeBody(embedding, {
				provider: '',
				api_format: 'openai_embeddings',
				destination_url: 'https://e.example',
				model: 'm',
				token: '',
				settings: { dimensions: '768' },
			}),
		).toEqual({ destination_url: 'https://e.example', model: 'm', settings: { dimensions: 768 } });
	});
	it('errorText includes contract field details', () => {
		const e = new ApiError(422, 'missing_required_field', 'Required field missing', {
			errors: [{ field: 'token', code: 'token_required', detail: 'no token stored' }],
		});
		expect(errorText(e)).toBe(
			'Required field missing (missing_required_field) — token: token_required — no token stored',
		);
	});
	it('parses the RFC 9457 services problem body so code and errors survive', () => {
		const body = {
			type: 'missing_required_field',
			title: 'Unprocessable Entity',
			status: 422,
			detail: 'The required field token is missing.',
			errors: [{ field: 'token', code: 'token_required', detail: 'no token stored' }],
		};
		const e = errorOf(422, body);
		expect(e).toBeInstanceOf(ApiError);
		expect(e.status).toBe(422);
		expect(e.code).toBe('missing_required_field');
		expect(e.message).toBe('The required field token is missing.');
		expect(e.details.errors).toEqual(body.errors);
		expect(errorText(e)).toBe(
			'The required field token is missing. (missing_required_field) — token: token_required — no token stored',
		);
		// The legacy nested envelope keeps working unchanged.
		const nested = errorOf(403, {
			error: { code: 'forbidden', message: 'nope', missing_role: 'tenant_admin' },
		});
		expect(nested.code).toBe('forbidden');
		expect(nested.details).toEqual({ missing_role: 'tenant_admin' });
	});
});

const blankStrata = () => ({
	provider: '',
	api_format: 'native',
	destination_url: '',
	model: '',
	token: '',
	settings: {},
});

const probeFor = (
	state: ServiceProbeOut['state'],
	extra: Partial<ServiceProbeOut> = {},
): ServiceProbeOut => ({
	service: 'llm_small',
	source: 'draft',
	// PROBE-1: a draft probe never echoes the draft destination; null when no row is stored.
	destination_url: null,
	state,
	http_status: state === 'reachable' ? 200 : state === 'unauthorized' ? 401 : null,
	status_class: state === 'reachable' ? '2xx' : null,
	latency_ms: 42,
	detail: null,
	...extra,
});

describe('/admin/services page', () => {
	it('renders the four groups in catalogue order, with rows in catalogue order and sources shown', async () => {
		api.servicesList.mockResolvedValue({
			services: baseViews({
				llm_small: {
					source: 'tenant',
					provider: 'acme',
					api_format: 'openai_chat',
					destination_url: 'https://api.example/v1',
					model: 'model-a',
					token_present: true,
				},
			}),
		});
		const { container } = render(ServicesPage);
		await settle();

		const groups = [...container.querySelectorAll<HTMLElement>('[data-testid^="service-group-"]')];
		expect(groups.map((g) => g.dataset.group)).toEqual(['llm', 'decision', 'models', 'data']);
		expect(groups.map((g) => g.dataset.testid)).toEqual([
			'service-group-llm',
			'service-group-decision',
			'service-group-models',
			'service-group-data',
		]);
		const keysOf = (id: string) =>
			[...container.querySelectorAll<HTMLElement>(`[data-testid="service-group-${id}"] [data-service]`)].map(
				(r) => r.dataset.service,
			);
		expect(keysOf('llm')).toEqual(['llm_small', 'llm_medium', 'llm_large', 'gate_judge']);
		expect(keysOf('decision')).toEqual(['decision_model']);
		expect(keysOf('models')).toEqual([
			'embedding',
			'reranker',
			'vlm',
			'ocr',
			'asr',
			'tts',
			'image_gen',
			'video_gen',
			'unlimited_svg',
			'jeveration',
			'docling',
			'media_discovery',
		]);
		expect(keysOf('data')).toEqual(['strata_rag', 'strata_ingest']);
		const small = screen.getByTestId('service-row-llm_small');
		expect(within(small).getByText('tenant')).toBeTruthy();
		expect(within(small).getByText('token present')).toBeTruthy();
		expect(within(screen.getByTestId('service-row-llm_medium')).getByText('unconfigured')).toBeTruthy();
		expect(
			within(screen.getByTestId('service-row-strata_rag')).getByText('standard_dependency'),
		).toBeTruthy();
	});

	it('shows write-only token inputs that never display a token and never mention platform fallback for models', async () => {
		api.servicesList.mockResolvedValue({
			services: baseViews({
				llm_small: {
					source: 'tenant',
					token_present: true,
					provider: 'acme',
					api_format: 'openai_chat',
					destination_url: 'https://api.example/v1',
					model: 'm',
				},
			}),
		});
		const { container } = render(ServicesPage);
		await settle();

		const small = screen.getByTestId('service-row-llm_small');
		const token = within(small).getByLabelText('Token') as HTMLInputElement;
		expect(token.type).toBe('password');
		expect(token.value).toBe('');
		expect(token.placeholder).toMatch(/Leave blank to keep the stored token/);
		expect(container.textContent).not.toMatch(/platform default|fallback/i);
		expect(screen.getByTestId('service-override-note-strata_rag').textContent).toMatch(/optional override/i);
		expect(screen.queryByTestId('service-override-note-llm_small')).toBeNull();
		expect(screen.queryByTestId('service-override-note-embedding')).toBeNull();
	});

	it('renders provider/format selects only where the catalogue defines them, and closed settings inputs', async () => {
		api.servicesList.mockResolvedValue({ services: baseViews() });
		render(ServicesPage);
		await settle();

		const llm = screen.getByTestId('service-row-llm_small');
		expect(within(llm).getByRole('combobox', { name: 'Provider' })).toBeTruthy();
		expect(within(llm).getByRole('combobox', { name: 'Format' })).toBeTruthy();
		const video = screen.getByTestId('service-row-video_gen');
		expect(within(video).getByRole('combobox', { name: 'Provider dialect' })).toBeTruthy();
		const embed = screen.getByTestId('service-row-embedding');
		expect(within(embed).queryByRole('combobox', { name: 'Provider' })).toBeNull();
		expect(within(embed).getByLabelText('dimensions')).toBeTruthy();
		const tts = screen.getByTestId('service-row-tts');
		expect(within(tts).getByLabelText('voice')).toBeTruthy();
		expect(within(tts).getByLabelText('language')).toBeTruthy();
		const image = screen.getByTestId('service-row-image_gen');
		expect(within(image).getByLabelText('size')).toBeTruthy();
	});

	it('Save with a blank token preserves the stored token (no token field in the PUT body)', async () => {
		const saved = baseViews({
			llm_small: {
				source: 'tenant',
				provider: 'acme',
				api_format: 'openai_chat',
				destination_url: 'https://api.example/v1',
				model: 'model-a',
				token_present: true,
			},
		});
		api.servicesList.mockResolvedValue({ services: saved });
		api.serviceSave.mockResolvedValue(saved[0]!);
		render(ServicesPage);
		await settle();

		const row = screen.getByTestId('service-row-llm_small');
		await fireEvent.click(within(row).getByRole('button', { name: 'Save' }));
		await settle();
		expect(api.serviceSave).toHaveBeenCalledWith(
			'llm_small',
			expect.objectContaining({
				provider: 'acme',
				api_format: 'openai_chat',
				destination_url: 'https://api.example/v1',
				model: 'model-a',
				settings: {},
			}),
		);
		const body = api.serviceSave.mock.calls[0]![1] as Record<string, unknown>;
		expect(body.token).toBeUndefined();
		expect(body.clear_token).toBeUndefined();
	});

	it('Save with a typed token sends it once as write-only and resets the input after the reply', async () => {
		api.servicesList.mockResolvedValue({ services: baseViews() });
		const saved = baseViews({
			llm_small: {
				source: 'tenant',
				provider: 'acme',
				api_format: 'openai_chat',
				destination_url: 'https://api.example/v1',
				model: 'model-a',
				token_present: true,
			},
		});
		api.serviceSave.mockResolvedValue(saved[0]!);
		render(ServicesPage);
		await settle();

		const row = screen.getByTestId('service-row-llm_small');
		const token = within(row).getByLabelText('Token') as HTMLInputElement;
		await fireEvent.input(token, { target: { value: 'tok-new-secret' } });
		await fireEvent.input(within(row).getByLabelText('Provider'), { target: { value: 'acme' } });
		await fireEvent.blur(within(row).getByLabelText('Provider'));
		await fireEvent.input(within(row).getByLabelText('Destination URL'), {
			target: { value: 'https://api.example/v1' },
		});
		await fireEvent.input(within(row).getByLabelText('Model'), { target: { value: 'model-a' } });
		await fireEvent.click(within(row).getByRole('button', { name: 'Save' }));
		await settle();
		expect(api.serviceSave).toHaveBeenCalledWith(
			'llm_small',
			expect.objectContaining({ token: 'tok-new-secret', provider: 'acme' }),
		);
		expect(within(row).getByText('token present')).toBeTruthy();
		expect((within(row).getByLabelText('Token') as HTMLInputElement).value).toBe('');
	});

	it('Test sends draft overrides (including a draft token) and renders the contract probe state', async () => {
		api.servicesList.mockResolvedValue({ services: baseViews() });
		api.serviceTest.mockResolvedValue(probeFor('reachable'));
		render(ServicesPage);
		await settle();

		const row = screen.getByTestId('service-row-llm_small');
		await fireEvent.input(within(row).getByLabelText('Provider'), { target: { value: 'acme' } });
		await fireEvent.blur(within(row).getByLabelText('Provider'));
		await fireEvent.input(within(row).getByLabelText('Destination URL'), {
			target: { value: 'https://draft.example/v1' },
		});
		await fireEvent.input(within(row).getByLabelText('Model'), { target: { value: 'model-a' } });
		await fireEvent.input(within(row).getByLabelText('Token'), { target: { value: 'draft-secret' } });
		await fireEvent.click(within(row).getByRole('button', { name: 'Test' }));
		await settle();
		expect(api.serviceTest).toHaveBeenCalledWith('llm_small', {
			destination_url: 'https://draft.example/v1',
			provider: 'acme',
			api_format: 'openai_chat',
			model: 'model-a',
			token: 'draft-secret',
		});
		const probe = screen.getByTestId('service-probe-llm_small');
		expect(probe.textContent).toContain('reachable');
		expect(probe.textContent).toContain('draft');
		expect(probe.textContent).toContain('HTTP 200 (2xx)');
		expect(probe.textContent).toContain('42 ms');
		expect(probe.textContent).not.toContain('draft-secret');
		// PROBE-1: the draft destination is never echoed by the probe result.
		expect(probe.textContent).not.toContain('https://draft.example/v1');
	});

	it('renders every contract probe state with its chip text and definition title', async () => {
		for (const state of PROBE_STATES) {
			expect(PROBE_STATE_INFO[state].description.length).toBeGreaterThan(0);
			api.servicesList.mockResolvedValue({ services: baseViews() });
			api.serviceTest.mockResolvedValue(probeFor(state));
			const { unmount } = render(ServicesPage);
			await settle();
			const row = screen.getByTestId('service-row-llm_small');
			await fireEvent.click(within(row).getByRole('button', { name: 'Test' }));
			await settle();
			expect(screen.getByTestId('service-probe-llm_small').textContent).toContain(state);
			unmount();
			vi.clearAllMocks();
		}
	});

	it('Clear calls DELETE and the row returns to unconfigured / standard_dependency', async () => {
		const views = baseViews({
			llm_small: {
				source: 'tenant',
				provider: 'acme',
				api_format: 'openai_chat',
				destination_url: 'https://api.example/v1',
				model: 'model-a',
				token_present: true,
			},
			strata_rag: {
				source: 'tenant',
				destination_url: 'https://strata.internal',
				token_present: true,
			},
		});
		api.servicesList.mockResolvedValue({ services: views });
		api.serviceDelete.mockImplementation(async (key: ServiceKey) =>
			key === 'strata_rag'
				? {
						service: 'strata_rag',
						source: 'standard_dependency',
						destination_url: null,
						provider: null,
						api_format: null,
						model: null,
						token_present: false,
						settings: {},
					}
				: {
						service: 'llm_small',
						source: 'unconfigured',
						destination_url: null,
						provider: null,
						api_format: null,
						model: null,
						token_present: false,
						settings: {},
					},
		);
		render(ServicesPage);
		await settle();

		const llm = screen.getByTestId('service-row-llm_small');
		await fireEvent.click(within(llm).getByRole('button', { name: 'Clear' }));
		await settle();
		expect(api.serviceDelete).toHaveBeenCalledWith('llm_small');
		expect(within(llm).getByText('unconfigured')).toBeTruthy();

		const strata = screen.getByTestId('service-row-strata_rag');
		await fireEvent.click(within(strata).getByRole('button', { name: 'Clear' }));
		await settle();
		expect(api.serviceDelete).toHaveBeenCalledWith('strata_rag');
		expect(within(strata).getByText('standard_dependency')).toBeTruthy();
	});

	it('read-only callers see disabled controls with the tenant_admin hint', async () => {
		session.set({ sub: 'u-2', name: 'Observer' }, { ...ADMIN, roles: [], effective_roles: [] });
		api.servicesList.mockResolvedValue({ services: baseViews() });
		render(ServicesPage);
		await settle();
		expect(screen.getByTestId('services-read-only').textContent).toMatch(/Tenant admin/);
		const row = screen.getByTestId('service-row-llm_small');
		const save = within(row).getByRole('button', { name: 'Save' }) as HTMLButtonElement;
		expect(save.disabled).toBe(true);
		expect(save.title).toMatch(/Tenant admin/);
	});
});

describe('ServiceRow component (direct)', () => {
	it('renders a probe failure detail and keeps the typed token out of the result', async () => {
		const spec = SERVICE_SPEC_BY_KEY.llm_small;
		const view: ServiceView = {
			service: 'llm_small',
			source: 'unconfigured',
			destination_url: null,
			provider: null,
			api_format: null,
			model: null,
			token_present: false,
			settings: {},
		};
		api.serviceTest.mockResolvedValue(
			probeFor('destination_not_allowed', {
				http_status: null,
				status_class: null,
				detail: 'destination refused by policy',
			}),
		);
		render(ServiceRow, { spec, view, canWrite: true });
		const row = screen.getByTestId('service-row-llm_small');
		await fireEvent.click(within(row).getByRole('button', { name: 'Test' }));
		await settle();
		expect(api.serviceTest).toHaveBeenCalledWith('llm_small', { api_format: 'openai_chat' });
		const probe = screen.getByTestId('service-probe-llm_small');
		expect(probe.textContent).toContain('destination_not_allowed');
		expect(probe.textContent).toContain('destination refused by policy');
	});
});

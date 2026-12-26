// The tenant services catalogue (docs/contracts/tenant-services/v1/catalogue.json): canonical keys in catalogue order,
// their closed formats/settings/provider values and the four UI groups the Services page renders in that order.
import { SERVICE_KEYS, type ProbeState, type ServiceKey, type ServiceSource } from '$lib/api/types/services';

export type ServiceGroupId = 'llm' | 'decision' | 'models' | 'data';

export interface ServiceGroup {
	id: ServiceGroupId;
	label: string;
	keys: readonly ServiceKey[];
}

/** UI groups, each in catalogue order (strata_rag / strata_ingest last). */
export const SERVICE_GROUPS: readonly ServiceGroup[] = [
	{ id: 'llm', label: 'LLM tiers', keys: ['llm_small', 'llm_medium', 'llm_large', 'gate_judge'] },
	{ id: 'decision', label: 'Decision model', keys: ['decision_model'] },
	{
		id: 'models',
		label: 'Models',
		keys: [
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
		],
	},
	{ id: 'data', label: 'Data plane', keys: ['strata_rag', 'strata_ingest'] },
];

export interface SettingsProperty {
	type: 'integer' | 'string';
	minimum?: number;
	minLength?: number;
	maxLength?: number;
}

export interface ServiceSpec {
	key: ServiceKey;
	label: string;
	/** Group in the contract catalogue (`llm`, `decision`, `retrieval`, `vision`, `documents`, `speech`, `media`, `strata`). */
	contract_group: string;
	group: ServiceGroupId;
	formats: readonly string[];
	provider_label: string | null;
	required_fields: readonly string[];
	optional_fields: readonly string[];
	required_any_of: readonly string[];
	closed_field_values: Readonly<Record<string, readonly string[]>>;
	settings_schema: Readonly<Record<string, SettingsProperty>>;
	default_model: string | null;
	default_model_format: string | null;
	absent_behavior: 'unconfigured' | 'standard_dependency';
	strata_standard_dependency: boolean;
	slot_sync: { owner: string; slot: string } | null;
}

const LLM_FORMATS = [
	'openai_chat',
	'inference_router',
	'anthropic_messages',
	'google_generate_content',
] as const;
const DECISION_FORMATS = [...LLM_FORMATS, 'systemone_jev'] as const;

const LLM_REQUIRED = ['provider', 'api_format', 'destination_url', 'model', 'token'] as const;

/** Every service in catalogue order. Kept in lockstep with catalogue.json by tests/unit/services-page.test.ts. */
export const SERVICE_SPECS: readonly ServiceSpec[] = [
	{
		key: 'llm_small',
		label: 'Small LLM',
		contract_group: 'llm',
		group: 'llm',
		formats: LLM_FORMATS,
		provider_label: 'Provider',
		required_fields: LLM_REQUIRED,
		optional_fields: [],
		required_any_of: [],
		closed_field_values: {},
		settings_schema: {},
		default_model: null,
		default_model_format: null,
		absent_behavior: 'unconfigured',
		strata_standard_dependency: false,
		slot_sync: null,
	},
	{
		key: 'llm_medium',
		label: 'Medium LLM',
		contract_group: 'llm',
		group: 'llm',
		formats: LLM_FORMATS,
		provider_label: 'Provider',
		required_fields: LLM_REQUIRED,
		optional_fields: [],
		required_any_of: [],
		closed_field_values: {},
		settings_schema: {},
		default_model: null,
		default_model_format: null,
		absent_behavior: 'unconfigured',
		strata_standard_dependency: false,
		slot_sync: { owner: 'strata_rag', slot: 'chat' },
	},
	{
		key: 'llm_large',
		label: 'Large LLM',
		contract_group: 'llm',
		group: 'llm',
		formats: LLM_FORMATS,
		provider_label: 'Provider',
		required_fields: LLM_REQUIRED,
		optional_fields: [],
		required_any_of: [],
		closed_field_values: {},
		settings_schema: {},
		default_model: null,
		default_model_format: null,
		absent_behavior: 'unconfigured',
		strata_standard_dependency: false,
		slot_sync: null,
	},
	{
		key: 'gate_judge',
		label: 'R1 gate judge',
		contract_group: 'llm',
		group: 'llm',
		formats: LLM_FORMATS,
		provider_label: 'Provider',
		required_fields: LLM_REQUIRED,
		optional_fields: [],
		required_any_of: [],
		closed_field_values: {},
		settings_schema: {},
		default_model: null,
		default_model_format: null,
		absent_behavior: 'unconfigured',
		strata_standard_dependency: false,
		slot_sync: null,
	},
	{
		key: 'decision_model',
		label: 'Decision model',
		contract_group: 'decision',
		group: 'decision',
		formats: DECISION_FORMATS,
		provider_label: 'Provider',
		required_fields: LLM_REQUIRED,
		optional_fields: [],
		required_any_of: [],
		closed_field_values: {},
		settings_schema: {},
		default_model: 'jev-latest',
		default_model_format: 'systemone_jev',
		absent_behavior: 'unconfigured',
		strata_standard_dependency: false,
		slot_sync: null,
	},
	{
		key: 'embedding',
		label: 'Embeddings',
		contract_group: 'retrieval',
		group: 'models',
		formats: ['openai_embeddings'],
		provider_label: null,
		required_fields: ['destination_url', 'token', 'model'],
		optional_fields: ['settings.dimensions'],
		required_any_of: [],
		closed_field_values: {},
		settings_schema: { dimensions: { type: 'integer', minimum: 1 } },
		default_model: null,
		default_model_format: null,
		absent_behavior: 'unconfigured',
		strata_standard_dependency: false,
		slot_sync: { owner: 'strata_rag', slot: 'embed' },
	},
	{
		key: 'reranker',
		label: 'Reranker',
		contract_group: 'retrieval',
		group: 'models',
		formats: ['cohere_rerank'],
		provider_label: null,
		required_fields: ['destination_url', 'token', 'model'],
		optional_fields: [],
		required_any_of: [],
		closed_field_values: {},
		settings_schema: {},
		default_model: null,
		default_model_format: null,
		absent_behavior: 'unconfigured',
		strata_standard_dependency: false,
		slot_sync: { owner: 'strata_rag', slot: 'rerank' },
	},
	{
		key: 'vlm',
		label: 'Vision model',
		contract_group: 'vision',
		group: 'models',
		formats: ['openai_chat'],
		provider_label: null,
		required_fields: ['destination_url', 'token', 'model'],
		optional_fields: [],
		required_any_of: [],
		closed_field_values: {},
		settings_schema: {},
		default_model: null,
		default_model_format: null,
		absent_behavior: 'unconfigured',
		strata_standard_dependency: false,
		slot_sync: { owner: 'strata_ingest', slot: 'vision' },
	},
	{
		key: 'ocr',
		label: 'OCR',
		contract_group: 'documents',
		group: 'models',
		formats: ['/v1/ocr'],
		provider_label: null,
		required_fields: ['destination_url', 'token', 'model'],
		optional_fields: [],
		required_any_of: [],
		closed_field_values: {},
		settings_schema: {},
		default_model: null,
		default_model_format: null,
		absent_behavior: 'unconfigured',
		strata_standard_dependency: false,
		slot_sync: { owner: 'strata_ingest', slot: 'ocr' },
	},
	{
		key: 'asr',
		label: 'Speech to text',
		contract_group: 'speech',
		group: 'models',
		formats: ['/v1/audio/transcriptions'],
		provider_label: null,
		required_fields: ['destination_url', 'token', 'model'],
		optional_fields: [],
		required_any_of: [],
		closed_field_values: {},
		settings_schema: {},
		default_model: null,
		default_model_format: null,
		absent_behavior: 'unconfigured',
		strata_standard_dependency: false,
		slot_sync: { owner: 'strata_ingest', slot: 'transcribe' },
	},
	{
		key: 'tts',
		label: 'Text to speech',
		contract_group: 'speech',
		group: 'models',
		formats: ['/api/tts/synthesize'],
		provider_label: null,
		required_fields: ['destination_url', 'token', 'model'],
		optional_fields: ['settings.voice', 'settings.language'],
		required_any_of: [],
		closed_field_values: {},
		settings_schema: {
			language: { type: 'string', minLength: 1, maxLength: 200 },
			voice: { type: 'string', minLength: 1, maxLength: 200 },
		},
		default_model: null,
		default_model_format: null,
		absent_behavior: 'unconfigured',
		strata_standard_dependency: false,
		slot_sync: null,
	},
	{
		key: 'image_gen',
		label: 'Image generation',
		contract_group: 'media',
		group: 'models',
		formats: ['/v1/images/generations'],
		provider_label: null,
		required_fields: ['destination_url', 'model'],
		optional_fields: ['token', 'settings.size'],
		required_any_of: [],
		closed_field_values: {},
		settings_schema: { size: { type: 'string', minLength: 1, maxLength: 200 } },
		default_model: null,
		default_model_format: null,
		absent_behavior: 'unconfigured',
		strata_standard_dependency: false,
		slot_sync: null,
	},
	{
		key: 'video_gen',
		label: 'Video generation',
		contract_group: 'media',
		group: 'models',
		formats: ['/v1/videos'],
		provider_label: 'Provider dialect',
		required_fields: ['destination_url', 'token', 'provider', 'model'],
		optional_fields: [],
		required_any_of: [],
		closed_field_values: { provider: ['kling', 'runway', 'veo', 'sora', 'seedance'] },
		settings_schema: {},
		default_model: null,
		default_model_format: null,
		absent_behavior: 'unconfigured',
		strata_standard_dependency: false,
		slot_sync: null,
	},
	{
		key: 'unlimited_svg',
		label: 'SVG generation',
		contract_group: 'media',
		group: 'models',
		formats: ['/api/svg'],
		provider_label: null,
		required_fields: ['destination_url'],
		optional_fields: ['token'],
		required_any_of: [],
		closed_field_values: {},
		settings_schema: {},
		default_model: null,
		default_model_format: null,
		absent_behavior: 'unconfigured',
		strata_standard_dependency: false,
		slot_sync: null,
	},
	{
		key: 'jeveration',
		label: 'Jeveration',
		contract_group: 'media',
		group: 'models',
		formats: ['/v1/text-to-image', '/v1/image-to-image', '/v1/dense'],
		provider_label: null,
		required_fields: ['destination_url', 'token'],
		optional_fields: [],
		required_any_of: [],
		closed_field_values: {},
		settings_schema: {},
		default_model: null,
		default_model_format: null,
		absent_behavior: 'unconfigured',
		strata_standard_dependency: false,
		slot_sync: null,
	},
	{
		key: 'docling',
		label: 'Docling conversion',
		contract_group: 'documents',
		group: 'models',
		formats: ['/v1/convert/file'],
		provider_label: null,
		required_fields: ['destination_url'],
		optional_fields: ['token'],
		required_any_of: [],
		closed_field_values: {},
		settings_schema: {},
		default_model: null,
		default_model_format: null,
		absent_behavior: 'unconfigured',
		strata_standard_dependency: false,
		slot_sync: null,
	},
	{
		key: 'media_discovery',
		label: 'Media discovery',
		contract_group: 'media',
		group: 'models',
		formats: ['native'],
		provider_label: null,
		required_fields: ['destination_url', 'token'],
		optional_fields: [],
		required_any_of: [],
		closed_field_values: {},
		settings_schema: {},
		default_model: null,
		default_model_format: null,
		absent_behavior: 'unconfigured',
		strata_standard_dependency: false,
		slot_sync: null,
	},
	{
		key: 'strata_rag',
		label: 'Strata RAG',
		contract_group: 'strata',
		group: 'data',
		formats: ['native'],
		provider_label: null,
		required_fields: [],
		optional_fields: ['destination_url', 'token'],
		required_any_of: ['destination_url', 'token'],
		closed_field_values: {},
		settings_schema: {},
		default_model: null,
		default_model_format: null,
		absent_behavior: 'standard_dependency',
		strata_standard_dependency: true,
		slot_sync: null,
	},
	{
		key: 'strata_ingest',
		label: 'Strata ingest',
		contract_group: 'strata',
		group: 'data',
		formats: ['native'],
		provider_label: null,
		required_fields: [],
		optional_fields: ['destination_url', 'token'],
		required_any_of: ['destination_url', 'token'],
		closed_field_values: {},
		settings_schema: {},
		default_model: null,
		default_model_format: null,
		absent_behavior: 'standard_dependency',
		strata_standard_dependency: true,
		slot_sync: null,
	},
];

export const SERVICE_SPEC_BY_KEY: Readonly<Record<ServiceKey, ServiceSpec>> = Object.fromEntries(
	SERVICE_SPECS.map((s) => [s.key, s]),
) as Record<ServiceKey, ServiceSpec>;

/** Every canonical key appears once in the catalogue order. */
export const CATALOGUE_KEYS: readonly ServiceKey[] = SERVICE_KEYS;

/** Common provider names offered as suggestions for free-form providers; the field also accepts any typed name. */
export const PROVIDER_SUGGESTIONS: readonly string[] = [
	'openai',
	'anthropic',
	'mistral',
	'google',
	'azure',
	'openrouter',
];

/** The contract's probe-state definitions, as shown beside a probe result. */
export const PROBE_STATE_INFO: Record<
	ProbeState,
	{ variant: 'ok' | 'warn' | 'err' | 'muted'; description: string }
> = {
	reachable: { variant: 'ok', description: 'HTTP 2xx' },
	unauthorized: { variant: 'err', description: 'HTTP 401 or 403' },
	unexpected_status: {
		variant: 'err',
		description: 'any other HTTP status, including 3xx; redirects are never followed',
	},
	unreachable: {
		variant: 'err',
		description: 'DNS, connect, TLS or timeout failure after destination-policy admission',
	},
	destination_not_allowed: {
		variant: 'err',
		description: 'destination-policy.json refused the URL or a resolved address',
	},
	unconfigured: {
		variant: 'warn',
		description: 'no tenant row for a model service; no request is made',
	},
};

/** Display text of a source value. */
export const SOURCE_VARIANT: Record<ServiceSource, 'ok' | 'accent' | 'warn'> = {
	tenant: 'ok',
	standard_dependency: 'accent',
	unconfigured: 'warn',
};

export const supportsProvider = (spec: ServiceSpec): boolean =>
	spec.provider_label !== null ||
	spec.required_fields.includes('provider') ||
	spec.optional_fields.includes('provider');

export const supportsFormat = (spec: ServiceSpec): boolean => spec.formats.length > 0;

export const sendsFormat = (spec: ServiceSpec): boolean =>
	spec.required_fields.includes('api_format') || spec.formats.length > 1;

export const supportsModel = (spec: ServiceSpec): boolean =>
	spec.required_fields.includes('model') || spec.optional_fields.includes('model');

export const hasSettings = (spec: ServiceSpec): boolean => Object.keys(spec.settings_schema).length > 0;

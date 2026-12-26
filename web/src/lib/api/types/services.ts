// Tenant services contract v1 (`docs/contracts/tenant-services/v1/catalogue.json`). Every canonical service is BYO:
// no platform model fallback, no environment default. Model services read `unconfigured` until the tenant saves a
// row; strata rows read `standard_dependency` until the tenant saves an optional override. Tokens are write-only:
// reads expose `token_present`, never the token.

/** Canonical service keys, in catalogue order. */
export const SERVICE_KEYS = [
	'llm_small',
	'llm_medium',
	'llm_large',
	'gate_judge',
	'decision_model',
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
	'strata_rag',
	'strata_ingest',
] as const;

export type ServiceKey = (typeof SERVICE_KEYS)[number];

/** The source of the registration a read returns. */
export type ServiceSource = 'tenant' | 'standard_dependency' | 'unconfigured';

/** A probe answer's source adds `draft` when a draft override was used. */
export type ProbeSource = ServiceSource | 'draft';

/** Probe states defined by the contract. */
export const PROBE_STATES = [
	'reachable',
	'unauthorized',
	'unexpected_status',
	'unreachable',
	'destination_not_allowed',
	'unconfigured',
] as const;

export type ProbeState = (typeof PROBE_STATES)[number];

export interface ServiceView {
	service: string;
	source: ServiceSource;
	destination_url: string | null;
	provider: string | null;
	api_format: string | null;
	model: string | null;
	token_present: boolean;
	settings: Record<string, unknown>;
}

export interface ServiceListOut {
	services: ServiceView[];
}

/** `PUT /api/services/{service}` body. Required fields are per service (catalogue `required_fields`). */
export interface ServiceWrite {
	destination_url?: string;
	provider?: string;
	api_format?: string;
	model?: string;
	token?: string;
	clear_token?: boolean;
	settings?: Record<string, unknown>;
}

/** `POST /api/services/{service}/test` body: optional draft overrides, never persisted or echoed. */
export interface ServiceTestIn {
	destination_url?: string;
	provider?: string;
	api_format?: string;
	model?: string;
	token?: string;
	settings?: Record<string, unknown>;
}

export interface ServiceProbeOut {
	service: string;
	source: ProbeSource;
	destination_url: string | null;
	state: ProbeState;
	http_status: number | null;
	status_class: string | null;
	latency_ms: number | null;
	detail: string | null;
}

export interface ServiceErrorField {
	field: string;
	code: string;
	detail: string;
}

/** Contract error body (`ServiceError`): RFC 9457 problem details (`application/problem+json`). */
export interface ServiceError {
	/** The contract code (`type` in the problem body). */
	type: string;
	title: string;
	status: number;
	detail: string;
	errors?: ServiceErrorField[];
	instance?: string | null;
	request_id?: string | null;
}

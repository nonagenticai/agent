// The `ServicesApi` contract: tenant service registrations over the HTTP routes of
// `docs/contracts/tenant-services/v1/catalogue.json` (agent read/write role: tenant_admin).
import type {
	ServiceKey,
	ServiceListOut,
	ServiceProbeOut,
	ServiceTestIn,
	ServiceView,
	ServiceWrite,
} from '$lib/api/types/services';

export type ServicesApi = {
	/** `GET /api/services` — every catalogue service in catalogue order; reads expose `token_present`, never a token. */
	servicesList(): Promise<ServiceListOut>;
	/** `GET /api/services/{service}` — one service: `tenant`, `standard_dependency` (strata only) or `unconfigured`. */
	serviceGet(service: ServiceKey): Promise<ServiceView>;
	/**
	 * `PUT /api/services/{service}` — save one registration (tenant_admin). Blank/omitted `token` preserves the stored
	 * token; `clear_token: true` deletes it and cannot be combined with a non-blank token. Strata rows are optional
	 * overrides and need at least one of `destination_url` or `token`.
	 */
	serviceSave(service: ServiceKey, input: ServiceWrite): Promise<ServiceView>;
	/** `DELETE /api/services/{service}` — clear the registration (tenant_admin); strata returns to `standard_dependency`. */
	serviceDelete(service: ServiceKey): Promise<ServiceView>;
	/**
	 * `POST /api/services/{service}/test` — probe the stored registration, with optional draft overrides (tenant_admin).
	 * Nothing is saved, and a draft token is never persisted or echoed. 422 `destination_not_allowed`, `invalid_format`
	 * and the other service error codes; the probe answer carries the contract `state`.
	 */
	serviceTest(service: ServiceKey, input?: ServiceTestIn): Promise<ServiceProbeOut>;
};

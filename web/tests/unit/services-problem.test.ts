// Tenant services RFC 9457 problem details: the services client reads `application/problem+json` from
// `type` and `errors` (contract `ServiceError`).
import { describe, expect, it } from 'vitest';
import { makeRequest } from '../../src/lib/api/http-client';
import { httpServices } from '../../src/lib/api/http/services';
import { ApiError } from '../../src/lib/api/errors';
import { errorText } from '../../src/routes/admin/services/logic';

const body = {
	type: 'missing_required_field',
	title: 'Unprocessable Entity',
	status: 422,
	detail: 'The required field token is missing.',
	errors: [{ field: 'token', code: 'token_required', detail: 'no token stored' }],
};

describe('services RFC 9457 problem details', () => {
	// @verify=TSA2.1.2
	it('parses RFC 9457 problems for /api/services', async () => {
		const fetchImpl = (async () =>
			new Response(JSON.stringify(body), {
				status: 422,
				headers: { 'content-type': 'application/problem+json' },
			})) as unknown as typeof fetch;
		const api = httpServices(
			makeRequest({
				activeTenant: () => '00000000-0000-7000-8000-000000000001',
				surface: () => 'admin',
				token: async () => 'test-token',
				fetchImpl,
			}),
		);
		let error: unknown;
		try {
			await api.serviceSave('llm_medium', {});
		} catch (e) {
			error = e;
		}
		expect(error).toBeInstanceOf(ApiError);
		const e = error as ApiError;
		expect(e.status).toBe(422);
		expect(e.code).toBe('missing_required_field');
		expect(e.message).toBe('The required field token is missing.');
		expect(e.details.errors).toEqual(body.errors);
		expect(errorText(e)).toContain('token: token_required');
	});

	// @verify=TSA3.3.1 (web side): instance and request_id are optional RFC 9457 members parsed into details.
	it('carries optional instance and request_id into the parsed problem details', async () => {
		const withIds = {
			...body,
			type: 'not_found',
			status: 404,
			detail: 'Route not found.',
			instance: '/api/services/llm_medium/unknown',
			request_id: 'req-7f3a',
		};
		const fetchImpl = (async () =>
			new Response(JSON.stringify(withIds), {
				status: 404,
				headers: { 'content-type': 'application/problem+json' },
			})) as unknown as typeof fetch;
		const api = httpServices(
			makeRequest({
				activeTenant: () => '00000000-0000-7000-8000-000000000001',
				surface: () => 'admin',
				token: async () => 'test-token',
				fetchImpl,
			}),
		);
		let error: unknown;
		try {
			await api.serviceGet('llm_medium');
		} catch (e) {
			error = e;
		}
		expect(error).toBeInstanceOf(ApiError);
		const e = error as ApiError;
		expect(e.status).toBe(404);
		expect(e.code).toBe('not_found');
		expect(e.details.instance).toBe('/api/services/llm_medium/unknown');
		expect(e.details.request_id).toBe('req-7f3a');
	});
});

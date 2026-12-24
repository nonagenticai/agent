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
});

// Tenant services over HTTP: the five routes of docs/contracts/tenant-services/v1/catalogue.json.
import type { Api } from '../client';
import { seg, type Req } from '../http-client';
import type { LiveMethod } from './routes';

type R<M extends keyof Api> = Awaited<ReturnType<Api[M]>>;

export const SERVICES_METHODS = [
	'servicesList',
	'serviceGet',
	'serviceSave',
	'serviceDelete',
	'serviceTest',
] as const satisfies readonly LiveMethod[];

export type ServicesMethod = (typeof SERVICES_METHODS)[number];

export function httpServices(req: Req): Pick<Api, ServicesMethod> {
	return {
		servicesList: () => req<R<'servicesList'>>('GET', '/api/services'),
		serviceGet: (service) => req<R<'serviceGet'>>('GET', `/api/services/${seg(service)}`),
		serviceSave: (service, input) =>
			req<R<'serviceSave'>>('PUT', `/api/services/${seg(service)}`, { body: input }),
		serviceDelete: (service) => req<R<'serviceDelete'>>('DELETE', `/api/services/${seg(service)}`),
		serviceTest: (service, input) =>
			input
				? req<R<'serviceTest'>>('POST', `/api/services/${seg(service)}/test`, { body: input })
				: req<R<'serviceTest'>>('POST', `/api/services/${seg(service)}/test`),
	};
}

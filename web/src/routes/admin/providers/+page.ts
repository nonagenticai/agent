import { redirect } from '@sveltejs/kit';

// T6 moved from /admin/providers to /admin/services with the tenant services contract.
export function load(): never {
	redirect(307, '/admin/services');
}

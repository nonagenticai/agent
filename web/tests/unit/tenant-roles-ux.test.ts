// Roles/permissions UX: implied roles in the catalog helpers, permission refusals that do not tell a tenant admin to
// ask a tenant admin, handover policy role hints, and J8 Toolsets' job-derived selection and role summary.
import { afterEach, describe, expect, it } from 'vitest';
import { cleanup, render, screen } from '@testing-library/svelte';
import RoleSetEditor from '../../src/lib/tenant/RoleSetEditor.svelte';
import { ApiError } from '../../src/lib/api/errors';
import {
	ROLE_IMPLIES,
	impliedBy,
	impliedRoles,
	rolesWithImplied,
	type Me,
	type Role,
	type RoleInfo,
} from '../../src/lib/api/types/core';
import { session } from '../../src/lib/auth/session.svelte';
import { forbiddenFollowUp, guardOutcome } from '../../src/lib/app.svelte';
import { toastState } from '../../src/lib/ui/toaster.svelte';
import { allowedRoles, forbiddenText } from '../../src/lib/write-outcome';
import {
	HANDOVER_POLICY_ROLES,
	canEditHandoverPolicy,
	writeAnyAttrs,
	writeAnyHint,
} from '../../src/lib/auth/roles';
import { initialSelection, roleConfigKind, roleConfigText } from '../../src/lib/ontology/toolsetsJ8';

const CATALOG: RoleInfo[] = [
	{
		key: 'tenant_admin',
		label: 'Tenant admin',
		description: 'Admin',
		implies: ['job_designer', 'release_manager', 'knowledge_manager', 'integrations_manager'],
	},
	{ key: 'job_designer', label: 'Job designer', description: 'Design', implies: [] },
	{ key: 'release_manager', label: 'Release manager', description: 'Release', implies: [] },
	{ key: 'knowledge_manager', label: 'Knowledge manager', description: 'Knowledge', implies: [] },
	{ key: 'integrations_manager', label: 'Integrations manager', description: 'Integrations', implies: [] },
	{ key: 'support_manager', label: 'Support manager', description: 'Manager', implies: ['support_agent'] },
	{ key: 'support_agent', label: 'Support agent', description: 'Agent', implies: [] },
	{ key: 'operator', label: 'Operator', description: 'Ops', implies: [] },
];

const me = (roles: Role[], opts: { viewAs?: Role[] | null; superAdmin?: boolean } = {}): Me => {
	const effective = roles;
	return {
		sub: 'u-1',
		actor: 'u-1',
		display_name: 'User One',
		super_admin: opts.superAdmin ?? false,
		tenant: { id: '00000000-0000-7000-8000-000000000001', name: 'Tenant', status: 'active' },
		active_tenant: '00000000-0000-7000-8000-000000000001',
		roles,
		effective_roles: effective,
		view_as: opts.viewAs ? { roles: opts.viewAs, expires_at: '2030-01-01T00:00:00Z' } : null,
	};
};

const adminRoles: Role[] = [
	'tenant_admin',
	'job_designer',
	'release_manager',
	'knowledge_manager',
	'integrations_manager',
];

afterEach(() => {
	session.set(null, null);
	cleanup();
});

describe('RoleSetEditor assignment picker', () => {
	it('shows each role description and its implied roles (no compact suppression)', () => {
		render(RoleSetEditor, { catalog: CATALOG, name: 'invite', value: [] });
		expect(screen.getByText('Admin')).toBeTruthy();
		expect(screen.getByText(/Also grants: Job designer, Release manager/)).toBeTruthy();
		expect(screen.getByText(/Also grants: Support agent/)).toBeTruthy();
	});
});

describe('role implication helpers', () => {
	it('computes implied roles from the catalog and falls back to ROLE_IMPLIES', () => {
		expect(impliedRoles(['tenant_admin'], CATALOG)).toEqual([
			'job_designer',
			'release_manager',
			'knowledge_manager',
			'integrations_manager',
		]);
		expect(impliedRoles(['support_manager'], CATALOG)).toEqual(['support_agent']);
		expect(impliedRoles(['tenant_admin'])).toEqual(ROLE_IMPLIES.tenant_admin);
		expect(impliedRoles(['job_designer'], CATALOG)).toEqual([]);
	});

	it('does not repeat explicitly held roles and computes reverse implication', () => {
		expect(rolesWithImplied(['tenant_admin', 'job_designer'], CATALOG)).toEqual(adminRoles);
		expect(impliedBy('job_designer', CATALOG)).toEqual(['tenant_admin']);
		expect(impliedBy('support_agent', CATALOG)).toEqual(['support_manager']);
		expect(impliedBy('tenant_admin', CATALOG)).toEqual([]);
	});
});

describe('permission refusal copy', () => {
	it('renders every allowed role from the server details', () => {
		const err = new ApiError(
			403,
			'forbidden',
			'this needs one of the support_manager or tenant_admin roles',
			{
				missing_role: 'support_manager',
				allowed_roles: ['support_manager', 'tenant_admin'],
			},
		);
		expect(allowedRoles(err)).toEqual(['tenant_admin', 'support_manager']);
		expect(forbiddenText(err)).toBe('Needs the Tenant admin or Support manager role.');
		expect(forbiddenText(new ApiError(403, 'forbidden', 'x', { missing_role: 'job_designer' }))).toBe(
			'Needs the Job designer role.',
		);
	});

	it('never tells a tenant_admin to ask a tenant admin', async () => {
		session.set({ sub: 'u-1', name: 'User One' }, me(adminRoles));
		const err = new ApiError(
			403,
			'forbidden',
			'this needs one of the support_manager or tenant_admin roles',
			{
				missing_role: 'support_manager',
				allowed_roles: ['support_manager', 'tenant_admin'],
			},
		);
		expect(forbiddenFollowUp(err)).toBe(
			'Your Tenant admin role does not include the Support manager role; add it to your account on Team & access.',
		);
		await guardOutcome(async () => {
			throw err;
		}, 'Saved.');
		expect(toastState.msg).toContain('Needs the Tenant admin or Support manager role.');
		expect(toastState.msg).not.toContain('Ask a tenant admin');
		expect(toastState.msg).toContain('Team & access');
	});

	it('says platform-only for a tenant_admin on a super_admin_required refusal', () => {
		session.set({ sub: 'u-1', name: 'User One' }, me(adminRoles));
		const err = new ApiError(403, 'super_admin_required', 'this needs the super_admin role');
		expect(forbiddenFollowUp(err)).toContain('platform-only');
		expect(forbiddenFollowUp(err)).not.toContain('Ask a tenant admin');
		session.set(null, null);
		expect(
			forbiddenFollowUp(new ApiError(403, 'super_admin_required', 'this needs the super_admin role')),
		).toBe('Ask a platform super admin for it.');
	});

	it('asks a tenant admin for the named role for a non-admin, and honours view-as', () => {
		session.set({ sub: 'u-2', name: 'Agent' }, me(['support_agent']));
		expect(forbiddenFollowUp(new ApiError(403, 'forbidden', 'x', { missing_role: 'support_manager' }))).toBe(
			'Ask a tenant admin to grant you the Support manager role.',
		);
		session.set({ sub: 'u-1', name: 'User One' }, me(adminRoles, { viewAs: ['support_agent'] }));
		expect(forbiddenFollowUp(new ApiError(403, 'forbidden', 'x', { missing_role: 'support_manager' }))).toBe(
			'You are viewing as fewer roles; exit view-as to do this.',
		);
	});
});

describe('handover policy role hints', () => {
	const who = (roles: Role[]) => ({
		superAdmin: false,
		member: true,
		has: (r: Role) => roles.includes(r),
	});

	it('tenant_admin and support_manager may edit; others see both roles named', () => {
		expect(HANDOVER_POLICY_ROLES).toEqual(['tenant_admin', 'support_manager']);
		expect(canEditHandoverPolicy(who(['tenant_admin']))).toBe(true);
		expect(canEditHandoverPolicy(who(['support_manager']))).toBe(true);
		expect(canEditHandoverPolicy(who(['support_agent']))).toBe(false);
		expect(writeAnyHint(HANDOVER_POLICY_ROLES)).toBe('Needs the Tenant admin or Support manager role');
		expect(writeAnyAttrs(who(['support_agent']), HANDOVER_POLICY_ROLES)).toEqual({
			disabled: true,
			title: 'Needs the Tenant admin or Support manager role',
		});
	});
});

describe('J8 Toolsets selection and role summary', () => {
	const meta = {
		roles: [
			{ role: 'qualifier' as const },
			{ role: 'procedure' as const },
			{ role: 'post_gate' as const },
			{ role: 'assistant' as const },
		],
		activities: [{ key: 'order_status' }, { key: 'support:start_return' }],
	};

	it('derives the initial role and activity from the job, not a template default', () => {
		expect(initialSelection(meta, 'procedure', '')).toEqual({
			role: 'procedure',
			activity: 'order_status',
		});
		expect(initialSelection(meta, 'assistant', 'support:start_return')).toEqual({
			role: 'assistant',
			activity: 'support:start_return',
		});
		// a role the job does not have falls back to procedure, else the first role
		expect(
			initialSelection({ ...meta, roles: [{ role: 'assistant' as const }] }, 'procedure', 'missing'),
		).toEqual({ role: 'assistant', activity: 'order_status' });
		expect(
			initialSelection({ roles: [{ role: 'qualifier' as const }], activities: [] }, 'procedure', 'x'),
		).toEqual({ role: 'qualifier', activity: 'x' });
	});

	it('explains which role is job-configurable and which are platform-derived', () => {
		expect(roleConfigKind({ configurable: true })).toBe('job');
		expect(roleConfigKind({ configurable: false })).toBe('platform');
		expect(roleConfigText({ role: 'assistant', configurable: true })).toBe('Job-configurable');
		expect(roleConfigText({ role: 'procedure', configurable: false })).toContain('Derived');
		expect(roleConfigText({ role: 'qualifier', configurable: false })).toContain('platform');
		expect(roleConfigText({ role: 'post_gate', configurable: false })).toContain('platform');
	});
});

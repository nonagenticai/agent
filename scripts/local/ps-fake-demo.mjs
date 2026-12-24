#!/usr/bin/env node
// ps-fake-demo.mjs — the tenant's external REST system for the local platform stack. `agent-demo-backends` was
// decommissioned 2026-11-18 and its frozen binary is gone; the demo_retail contract now lives in the platform DATABASE
// (the connector template's per-op rows, authored in ps-lib.mjs). This process serves that same contract in memory:
// the template's ok fixture for every op path the template declares, its fault fixtures when `x-demo-env: test` and a
// fault is active, and the admin routes the harness seeds/observes through. Nothing is persisted.
//
//   <METHOD> <op path from templateOps()>   -> the op's ok fixture body (status 200); a W/X/P op also records a write
//   GET  /customers?q=                       -> {customers:[{customer_id,email,name}]} (admin; the template's party.list
//                                               uses ?email= and is served from the route table)
//   POST /admin/reset                        -> reset memory to the fixture default, 200
//   PUT  /admin/faults  {operation,mode[,count]}  -> arm a fault (mode "none" clears); only honoured under x-demo-env: test
//   GET  /admin/faults                       -> armed faults
//   POST /admin/scenarios/{name}             -> record a named scenario, 200; GET /admin/scenarios lists them
//   GET  /admin/records/{table}              -> {table, rows} of what side-effect ops wrote (orders, cases, ...)
//   GET  /health                             -> {status:"ok"}
//   authorization and x-demo-tenant are accepted and ignored. All routes live under the connection base_url's /api.
// Env: PS_DEMO_PORT (default 8197). Flags: --port <n>, --selftest.
import { createServer } from 'node:http';
import { templateOps, opKey, DEMO_CUSTOMERS } from './ps-lib.mjs';

const argv = process.argv.slice(2);
const argOf = (name) => {
	const i = argv.indexOf(name);
	if (i >= 0) return argv[i + 1];
	const eq = argv.find((a) => a.startsWith(`${name}=`));
	return eq ? eq.slice(name.length + 1) : undefined;
};
const SELFTEST = argv.includes('--selftest');
const PORT = Number(argOf('--port') ?? process.env.PS_DEMO_PORT ?? 8197);
const PREFIX = '/api'; // the connection base_url is http://.../api; admin direct calls use the same prefix

const SCENARIOS = ['late-delivery', 'return-window-expired', 'duplicate-charge', 'pending-charge', 'warranty-defect'];
// mode -> the fault fixture outcome the template authored for this op (tplOp's fault_map / fixtures).
const OUTCOME = new Map([
	['timeout', 'timeout'],
	['applied_timeout', 'timeout'],
	['upstream_unavailable', 'upstream_unavailable'],
	['5xx', 'upstream_unavailable'],
	['error', 'upstream_unavailable'],
	['unavailable', 'upstream_unavailable'],
	['not_found', 'not_found'],
	['404', 'not_found'],
	['connector_auth_failed', 'connector_auth_failed'],
	['auth', 'connector_auth_failed'],
	['401', 'connector_auth_failed'],
]);

const escape = (s) => s.replace(/[.*+?^${}()|[\]\\]/g, '\\$&');
// "/orders/{{canonical.order_id}}?x=..." -> /^\/orders\/[^/]+\/?$/ (query is not matched: any value is served)
const compile = (path) => {
	const segs = path.split('?')[0].split('/').filter(Boolean);
	return new RegExp(`^/${segs.map((s) => (/^\{\{[^}]+\}\}$/.test(s) ? '[^/]+' : escape(s))).join('/')}/?$`);
};

// method + path-template -> first op declaring it (POST /cases and POST /shipments/problems repeat; same ok body)
const routes = [];
for (const op of templateOps()) {
	const key = `${op.method} ${op.path.split('?')[0]}`;
	if (routes.some((r) => r.key === key)) continue;
	routes.push({ key, method: op.method, pattern: compile(op.path), op, ok: (op.fixtures ?? []).find((f) => f.outcome === 'ok') });
}

const seedCustomers = () => DEMO_CUSTOMERS.map((c) => ({ ...c }));
let customers = seedCustomers();
const records = new Map(); // table -> rows written by side-effect ops
const faults = new Map(); // operation name -> {mode,count?}
let scenarios = [];

function reset() {
	customers = seedCustomers();
	records.clear();
	faults.clear();
	scenarios = [];
}

const json = (res, status, body, headers = {}) => {
	if (res.writableEnded || res.destroyed) return;
	res.writeHead(status, { 'content-type': 'application/json', ...headers });
	res.end(body === undefined ? '' : JSON.stringify(body));
};
const readBody = (req) =>
	new Promise((resolve) => {
		const parts = [];
		req.on('data', (c) => parts.push(c));
		req.on('end', () => {
			const text = Buffer.concat(parts).toString();
			if (!text) return resolve(null);
			try {
				resolve(JSON.parse(text));
			} catch {
				resolve(text);
			}
		});
		req.on('error', () => resolve(null));
	});

// the active fault for this op, consumed once per count; x-demo-env: test only (prod traffic never fails)
function takeFault(req, op) {
	if (String(req.headers['x-demo-env'] ?? '').toLowerCase() !== 'test') return null;
	const names = new Set([opKey(op), `${op.object}.${op.verb}`]);
	for (const [name, entry] of faults) {
		if (!names.has(name)) continue;
		if (entry.count !== undefined) {
			entry.count -= 1;
			if (entry.count <= 0) faults.delete(name);
		}
		return entry;
	}
	return null;
}

function recordWrite(op, path, request, response) {
	const table = path.split('/').filter(Boolean)[0] ?? 'misc';
	const rows = records.get(table) ?? [];
	rows.push({
		...(response && typeof response === 'object' ? response : {}),
		operation: opKey(op),
		method: op.method,
		path,
		at: new Date().toISOString(),
		request,
	});
	records.set(table, rows);
}

async function serveAdmin(req, res, path, url) {
	const method = req.method;
	if (method === 'GET' && path === '/customers' && url.searchParams.has('q')) {
		const q = String(url.searchParams.get('q') ?? '').toLowerCase();
		return json(res, 200, { customers: customers.filter((c) => !q || `${c.customer_id} ${c.email} ${c.name}`.toLowerCase().includes(q)) });
	}
	if (method === 'GET' && path === '/admin/scenarios') return json(res, 200, { scenarios: SCENARIOS });
	if (method === 'POST' && path.startsWith('/admin/scenarios/')) {
		const name = decodeURIComponent(path.slice('/admin/scenarios/'.length));
		scenarios.push(name);
		return json(res, 200, { ok: true, scenario: name });
	}
	if (method === 'POST' && path === '/admin/reset') {
		const body = await readBody(req);
		reset();
		return json(res, 200, { ok: true, seeded: customers.length, ...(body && typeof body === 'object' && body.seed !== undefined ? { seed: body.seed } : {}) });
	}
	if (path === '/admin/faults') {
		if (method === 'GET') return json(res, 200, { faults: [...faults].map(([operation, f]) => ({ operation, ...f })) });
		if (method === 'PUT') {
			const body = (await readBody(req)) ?? {};
			const operation = typeof body.operation === 'string' ? body.operation : '';
			if (!operation) return json(res, 422, { error: 'operation is required' });
			const mode = String(body.mode ?? '');
			if (mode === 'none' || !mode) faults.delete(operation);
			else faults.set(operation, { mode, ...(body.count !== undefined ? { count: Number(body.count) } : {}) });
			return json(res, 200, { ok: true, operation, mode: mode || 'none' });
		}
		return json(res, 405, { error: 'method not allowed' });
	}
	if (method === 'GET' && path.startsWith('/admin/records/')) {
		const table = decodeURIComponent(path.slice('/admin/records/'.length).split('/')[0]);
		return json(res, 200, { table, rows: records.get(table) ?? [] });
	}
	return json(res, 404, { error: { code: 'not_found' } });
}

async function serveOp(req, res, path) {
	const route = routes.find((r) => r.method === req.method && r.pattern.test(path));
	if (!route) return json(res, 404, { error: { code: 'not_found' } });
	const body = await readBody(req);
	const fault = takeFault(req, route.op);
	if (fault) {
		const outcome = OUTCOME.get(String(fault.mode).toLowerCase());
		const fix = outcome && (route.op.fixtures ?? []).find((f) => f.outcome === outcome);
		if (fix) {
			if (fix.status === 0) return req.socket.destroy(); // the template's timeout fixture: no response at all
			return json(res, fix.status, fix.body ?? {});
		}
	}
	if (['W', 'X', 'P'].includes(route.op.side_effect)) recordWrite(route.op, path, body, route.ok?.body);
	return json(res, route.ok?.status ?? 200, route.ok?.body ?? {});
}

const server = createServer(async (req, res) => {
	try {
		const url = new URL(req.url ?? '/', 'http://127.0.0.1');
		const path = url.pathname.startsWith(`${PREFIX}/`) ? url.pathname.slice(PREFIX.length) : url.pathname;
		if (path === '/health') return json(res, 200, { status: 'ok' });
		if (path.startsWith('/admin/') || (path === '/customers' && url.searchParams.has('q'))) return await serveAdmin(req, res, path, url);
		return await serveOp(req, res, path);
	} catch (e) {
		// The exception detail stays on the server console; a response never carries stack or internal messages.
		console.error(`ps-fake-demo request failed: ${e?.stack ?? e}`);
		json(res, 500, { error: { code: 'fake_error' } });
	}
});

async function selftest() {
	await new Promise((resolve) => server.listen(0, '127.0.0.1', resolve));
	const base = `http://127.0.0.1:${server.address().port}`;
	const hit = async (path, init) => {
		const r = await fetch(base + path, init);
		return { status: r.status, json: await r.json().catch(() => null) };
	};
	try {
		const c = await hit('/api/customers?q=');
		if (c.status !== 200 || !c.json?.customers?.length) throw new Error(`GET /api/customers?q= -> ${c.status} ${JSON.stringify(c.json)}`);
		const o = await hit('/api/orders?customer_id=C-1');
		if (o.status !== 200 || !o.json?.orders?.length) throw new Error(`GET /api/orders -> ${o.status} ${JSON.stringify(o.json)}`);
		const r = await hit('/api/admin/reset', { method: 'POST' });
		if (r.status !== 200) throw new Error(`POST /api/admin/reset -> ${r.status} ${JSON.stringify(r.json)}`);
		console.log('selftest ok');
		await new Promise((resolve) => server.close(resolve));
		process.exit(0);
	} catch (e) {
		console.error(`selftest failed: ${e.message}`);
		await new Promise((resolve) => server.close(resolve));
		process.exit(1);
	}
}

if (SELFTEST) selftest();
else server.listen(PORT, '127.0.0.1', () => console.log(`ps-fake-demo on 127.0.0.1:${PORT} (${routes.length} routes)`));

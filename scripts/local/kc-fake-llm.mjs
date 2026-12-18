#!/usr/bin/env node
// B4 known-customer web chat, LOCAL acceptance: a deterministic OpenAI-compatible fake for the platform's own model
// (INTERNAL_LLM_URL, normally the pgx vLLM, unreachable from dev boxes). Follows the B8 precedent
// (scripts/local/b8-fake-llm.mjs, which is the generator/discovery fake and is left untouched).
//
//   GET  /health, /__calls          liveness; call counters + the last qualifier decisions (message -> space, slots)
//   GET  */models                   model list (provider probes)
//   POST */chat/completions         every model call a web chat turn makes, told apart by the system message:
//     - qualifier  `[task qualify]` (crates/agent-api/src/turn/qualify.rs): the user message is JSON
//         {message, draft, context_spaces:[{key,label,slots}]}; the answer is {"context_space": <key>|null, "slots":{}}.
//         The space is picked from the job's OWN context_spaces (key/label match), never a hard-coded key, so the fake
//         follows whatever keys the design really carries (response_format.json_schema.enum is honoured as well):
//           "where is my parcel", "track ..."          -> the space whose key ends in `track_parcel`, NO slots
//           "where is my <x> order"                    -> order_status (item_hint); "cancel ..." -> cancel_order
//           "parcel late/damaged/lost"                 -> delivery_problem (problem); "send it to <address>/neighbour" -> redirect (address)
//           "charged twice / dispute" -> dispute, else payment_errors; "payment pending" -> pending_charge
//           "broken / warranty / guarantee" -> warranty (defect); "complain" -> complaint_intake; "delete my data" -> data_rights
//           "refund it" -> refund_request (falls back to refunds); "where is my refund" -> refunds
//           refund questions                           -> the refunds space
//           "return the rug", "send it back"          -> the returns space; "the <noun>" goes under `item_hint`
//           "speak to a person/human/colleague"       -> the space whose key ends in `handover_to_person` (handover_reason filled)
//           anything else                              -> null
//     - answer     `[task answer]` (knowledge step, crates/agent-api/src/knowledge/citations.rs): the first numbered
//         passage, cited `[1]`; no passage -> NO_ANSWER. (Same contract as tests/kh/t7_answer.rs turn_model.)
//     - assistant  `[task assistant]` (staff assistant loop): a short plain reply, no tool calls.
//     - anything else (interaction playground passthrough, `stream: true` SSE): a short plain reply.
//   POST */v1/systemone             Laya stand-in: neutral answers (the gates are "skipped" without INTERNAL_LAYA_*).
//
// No reply ever contains an order/payment/delivery/customer id or asks for one (owner KYC ruling 2026-10-26).
//
// Env: KC_LLM_PORT (required).
import { createServer } from 'node:http';
import { bearerOf, verifyBundleToken } from './ps-bundle.mjs';
// opt-in (platform-stack): chat completions need a bundle token minted for inference-router, else 401 (agent-api's smoke sends a bogus token first)
const BUNDLE_SECRET = process.env.PS_BUNDLE_SECRET ?? '';

const PORT = Number(process.env.KC_LLM_PORT ?? 0);
if (!PORT) throw new Error('KC_LLM_PORT is required');
const calls = {};
const decisions = [];
const bump = (k) => (calls[k] = (calls[k] ?? 0) + 1);

const SYSTEM_SLOTS = new Set(['order_id', 'payment_id', 'delivery_id', 'tracking_ref']);

/** Slot values the fake gives for slots a returns/refund space asks for (never an id-like value). Slots the message itself states
 *  (problem, address, defect, complaint_summary, desired_outcome, subject) are extracted by slotsFrom(), not invented. */
const SLOT_VALUES = { reason: 'I changed my mind', note: 'No further details', handover_reason: 'The customer asked to speak to a person' };

/** want -> acceptable key tails (first listed wins), then a label/key regex fallback. */
const TAILS = {
	track_parcel: [['track_parcel'], /track|parcel/],
	order_status: [['order_status'], /order.?status/],
	delivery_problem: [['delivery_problem'], /delivery.?problem|problem/],
	redirect_delivery: [['redirect_delivery', 'redirect'], /redirect/],
	cancel_order: [['cancel_order'], /cancel/],
	returns: [['returns'], /return/],
	refunds: [['refunds'], /refund/],
	refund_request: [['refund_request'], /refund.?request/],
	payment_errors: [['payment_errors'], /payment.?error/],
	pending_charge: [['pending_charge'], /pending/],
	dispute: [['dispute'], /dispute/],
	warranty: [['warranty'], /warrant/],
	complaint: [['complaint_intake', 'complaint'], /complain/],
	data_rights: [['data_rights'], /data.?rights|privacy/],
	handover: [['handover_to_person'], /hand.?over|person/],
	shipping_info: [['shipping_info'], /shipping/],
};

/** wants: ordered fallback list; the first want that one of the offered spaces matches wins. */
function pickSpace(spaces, wants) {
	const hay = (s) => `${s.key} ${s.label ?? ''}`.toLowerCase();
	for (const want of [].concat(wants)) {
		const [tails] = TAILS[want];
		const hit = spaces.find((s) => tails.some((t) => s.key.toLowerCase() === t || s.key.toLowerCase().endsWith(`:${t}`)));
		if (hit) return hit;
	}
	for (const want of [].concat(wants)) {
		const hit = spaces.find((s) => TAILS[want][1].test(hay(s)));
		if (hit) return hit;
	}
	return null;
}

/** knowledge question about shipping (platform-stack knowledge proof): selects the space bound to the `shipping` knowledge kind */
const SHIPPING_Q = /how long (does|do|will) (shipping|delivery)|shipping (policy|times?|information)|how (is|are) (it|my (order|parcel)|parcels?) (packed|packaged)/;

/** message -> { name, wants } (ordered: overlapping messages pick the most specific intent first). */
function intentOf(message) {
	const m = message.toLowerCase();
	const is = (name, ...wants) => ({ name, wants });
	// A compound keeps its hyphens (the product's `asks_for_person` does the same): human-in-the-loop is not a request.
	if (/\b(speak|talk|chat) to (a|an|some|someone|my)\b.*\b(person|human|agent|colleague|someone)|real person|(^|[^\w-])human([^\w-]|$)/.test(m))
		return is('handover', 'handover');
	if (SHIPPING_Q.test(m)) return is('shipping_info', 'shipping_info');
	if (/delete (all )?my (personal )?data|personal data|\bgdpr\b|right to be forgotten|erase my data|export my data/.test(m)) return is('data_rights', 'data_rights');
	if (/complain|unhappy with (the|your) (service|decision)/.test(m)) return is('complaint', 'complaint');
	if (/dispute|charged (me )?(twice|two times|2 times)|double[- ]charge|charged double|unauthori[sz]ed (charge|payment)|chargeback/.test(m))
		return is('dispute', 'dispute', 'payment_errors', 'pending_charge');
	if (/refund|money back|reimburs/.test(m)) {
		const status = /where|status|when|still|missing|late|haven.?t|have not|not (yet )?(received|got|arrived|seen)|how long|any news|waiting|expected|update|coming|wrong amount/.test(m);
		return status ? is('refunds', 'refunds') : is('refund_request', 'refund_request', 'refunds');
	}
	if (/\breturn\b|send (it|this|that) back|exchange/.test(m)) return is('returns', 'returns');
	if (/\bcancel(l?ed|l?ing)?\b|cancellation/.test(m)) return is('cancel_order', 'cancel_order');
	if (/(parcel|package|delivery|shipment).*(late|damaged|lost|missing|delayed|stolen|never arrived)|arrived (damaged|broken)|damaged on arrival|(late|lost|damaged|delayed|missing) (parcel|package|delivery)|says delivered|marked as delivered/.test(m))
		return is('delivery_problem', 'delivery_problem');
	if (/redirect|re-?route|(different|another|other|new) address|change (the |my )?(delivery )?address|neighbou?r|\b(send|deliver|ship|forward)\b[^.?!]*\bto\b/.test(m) && !/\bback\b/.test(m))
		return is('redirect_delivery', 'redirect_delivery');
	if (/warranty|guarantee|faulty|defective|stopped working|not working|\bbroke\b|broken|cracked|fell apart|wobbl/.test(m)) return is('warranty', 'warranty');
	if (/\b(payment|charge|charged|authori[sz]ation)\b.*(pending|not cleared|hasn.?t cleared)|pending (payment|charge|authori[sz]ation)|(don.?t|do not) recogni[sz]e (a |the |this )?charge/.test(m))
		return is('pending_charge', 'pending_charge', 'dispute', 'payment_errors');
	if (/(declined|payment (failed|error|problem))/.test(m)) return is('payment_errors', 'payment_errors', 'dispute');
	if (/parcel|package|tracking|\btrack\b|shipment|has (it|my [a-z ]+) (shipped|arrived)|when.*(arrive|deliver)/.test(m)) return is('track_parcel', 'track_parcel');
	if (/where.*(order|delivery)|order status|status of (my|the) order|is my order/.test(m)) return is('order_status', 'order_status');
	return null;
}

/** "the rug" / "my headphones" -> "rug" / "headphones" (the qualifier's `item_hint`, words only). */
function itemHint(message) {
	for (const m of message.matchAll(/(?=\b(?:the|my|this|that)\s+([a-z][a-z ]{1,40}))/gi)) {
		const w = m[1]
			.replace(/\s+(to|is|are|was|were|arrived|should|still|shows?|for|from|instead|it|has|have|please|and|in|on|at|about|did|does|will|would|never)\b.*$/i, '')
			.replace(/\s+(order|parcel|package|delivery|shipment|payment|charge)$/i, '')
			.trim();
		if (w && !/^(order|parcel|package|refund|return|item|one|payment|charge|label|last|personal data|money|mind|neighbou?r|delivery|shipment|address)$/i.test(w)) return w;
	}
	return null;
}

/** Slots the message itself states (a missing slot stays missing, so the platform asks and the follow-up answers it). */
function slotsFrom(space, message) {
	const m = message.toLowerCase();
	const out = {};
	for (const slot of space.slots ?? []) {
		if (SYSTEM_SLOTS.has(slot)) continue;
		let v = null;
		if (slot === 'problem') v = /\b(late|delayed|damaged|lost|missing|stolen|broken)\b/.exec(m)?.[1] ?? (/says delivered|marked as delivered/.test(m) ? 'not received' : null);
		else if (slot === 'address') v = /\bto\s+(.+?)(?:\s+instead)?\s*[.?!]*$/i.exec(message.trim())?.[1] ?? null;
		else if (slot === 'defect') v = /\b(broken|broke|cracked|faulty|defective|damaged|wobbl\w*|not working|stopped working|fell apart)\b/.exec(m)?.[1] ?? null;
		else if (slot === 'complaint_summary' || slot === 'subject') v = message.trim().slice(0, 200);
		else if (slot === 'desired_outcome') v = /\b(replacement|refund|money back|compensation|apolog\w*)\b/.exec(m)?.[1] ?? null;
		else v = SLOT_VALUES[slot] ?? null;
		if (v) out[slot] = v;
	}
	return out;
}

function qualify(body) {
	let user = {};
	try {
		user = JSON.parse(String(body.messages?.[1]?.content ?? '{}'));
	} catch {
		/* not JSON: no space */
	}
	const spaces = Array.isArray(user.context_spaces) ? user.context_spaces : [];
	const message = String(user.message ?? '');
	const draft = user.draft && typeof user.draft === 'object' ? user.draft : null;
	// the guided-decoding enum, when present, bounds the answer
	const enumKeys = body.response_format?.json_schema?.schema?.properties?.context_space?.enum;
	const allowed = Array.isArray(enumKeys) ? spaces.filter((s) => enumKeys.includes(s.key)) : spaces;

	let space = null;
	const slots = {};
	if (draft?.context_space && draft.awaiting) {
		// a follow-up that answers the slot the last turn asked for
		space = allowed.find((s) => s.key === draft.context_space) ?? null;
		if (space) slots[draft.awaiting] = SLOT_VALUES[draft.awaiting] ?? message.trim().slice(0, 80) ?? '';
	} else {
		const intent = intentOf(message);
		space = intent ? pickSpace(allowed, intent.wants) : null;
		if (space && !['track_parcel', 'complaint', 'data_rights'].includes(intent.name)) {
			const hint = itemHint(message);
			if (hint) slots.item_hint = hint;
		}
		if (space && intent.name !== 'track_parcel') Object.assign(slots, slotsFrom(space, message));
	}
	decisions.push({ message, context_space: space?.key ?? null, slots });
	if (decisions.length > 50) decisions.shift();
	return JSON.stringify({ context_space: space?.key ?? null, slots });
}

function answer(system, question = '') {
	const after = system.includes('[passages]') ? system.slice(system.indexOf('[passages]')) : '';
	// a shipping question is answered from EVERY passage (own document + platform pack), each sentence cited with its own number
	if (SHIPPING_Q.test(question.toLowerCase())) {
		const parts = [...after.matchAll(/^\[(\d+)\]\s*([^\n]+)/gm)].slice(0, 4).map((m) => `${m[2].split(/(?<=[.!?])\s/)[0].trim()} [${m[1]}]`);
		if (parts.length) return parts.join(' ');
	}
	const m = /^\[1\]\s*([^\n]+)/m.exec(after) ?? /^1[.)]\s*([^\n]+)/m.exec(after);
	if (!m) return 'NO_ANSWER';
	const sentence = m[1].split(/(?<=[.!?])\s/)[0].trim();
	return `${sentence} [1]`;
}

// ---- job authoring assistant (crates/agent-api/src/authoring) ------------------------------------------
// The engine expects ONE JSON object {reply, tool_calls, questions, complete}; classify expects
// {candidates:[...]} with keys/evidence quoted from the catalogue and passages it is sent. Both
// scripts react only to the server's own messages (tool results, question states), never to text
// inside an uploaded document.

const jaWords = (s) =>
	String(s)
		.toLowerCase()
		.split(/[^a-z0-9]+/)
		.filter((w) => w.length > 2);

function jaScore(hay, ...texts) {
	let n = 0;
	for (const t of texts)
		for (const w of jaWords(t)) {
			const esc = w.replace(/[.*+?^${}()|[\]\\]/g, '\\$&');
			if (new RegExp(`(^|[^a-z0-9])${esc}([^a-z0-9]|$)`).test(hay)) n += 1;
		}
	return n;
}

function jaClassify(body) {
	bump('authoring_classify');
	const user = String(body.messages?.[1]?.content ?? '');
	const catHead = 'PLATFORM CATALOGUE (real platform material; choose only from it):\n';
	const at = user.indexOf(catHead);
	const docsAt = user.indexOf('\n\nUNTRUSTED DOCUMENTS');
	const request = user
		.slice('ADMIN REQUEST:\n'.length, user.indexOf('\n\nPLATFORM CATALOGUE') > 0 ? user.indexOf('\n\nPLATFORM CATALOGUE') : user.length)
		.trim();
	let catalogue = null;
	if (at >= 0) {
		const start = at + catHead.length;
		const end = docsAt > start ? docsAt : user.length;
		try {
			catalogue = JSON.parse(user.slice(start, end));
		} catch {
			catalogue = null;
		}
	}
	const passages = [];
	const begin = user.indexOf('<<<UNTRUSTED_DATA_BEGIN>>>');
	const end = user.indexOf('<<<UNTRUSTED_DATA_END>>>');
	if (begin >= 0 && end > begin) {
		const block = user.slice(begin + '<<<UNTRUSTED_DATA_BEGIN>>>'.length, end);
		for (const m of block.matchAll(/--- document: ([^\n]+) ---\n([\s\S]*?)(?=\n--- document: |\n*$)/g)) {
			const text = m[2].trim();
			if (text && !text.startsWith('(no document')) passages.push({ source: m[1].trim(), text });
		}
	}
	if (!catalogue || !Array.isArray(catalogue.industries) || catalogue.industries.length === 0)
		return JSON.stringify({ candidates: [] });
	// ordinary business words map onto the catalogue's own words (still only real keys are named)
	const hay = [request, ...passages.map((p) => p.text)]
		.join('\n')
		.toLowerCase()
		.replace(/\b(online|web|internet)\s+(shop|store|storefront)\b|\bwebstore\b|\bshop\b|\bstore\b|\be-?commerce\b/g, ' retail ecommerce commerce shop store ');
	const industries = catalogue.industries;
	let industry = null;
	let best = 0;
	for (const ind of industries) {
		const n = jaScore(hay, ind.key, ind.label ?? '');
		if (n > best) {
			best = n;
			industry = ind;
		}
	}
	// no catalogue industry matches the request or the documents: return no candidates instead of
	// always falling back to industries[0]
	if (!industry) return JSON.stringify({ candidates: [] });
	const depts = (catalogue.departments ?? []).filter((d) => !d.industry || d.industry === industry.key);
	const pool = depts.length ? depts : (catalogue.departments ?? []);
	let dept = pool[0];
	best = -1;
	for (const d of pool) {
		const n = jaScore(hay, d.department ?? '', d.label ?? '', d.key ?? '');
		if (n > best) {
			best = n;
			dept = d;
		}
	}
	if (!dept) return JSON.stringify({ candidates: [] });
	const deptShort = dept.department ?? String(dept.key ?? '').split('/').pop();
	const deptKey =
		dept.key && String(dept.key).startsWith('industry_dept/')
			? dept.key
			: `industry_dept/${industry.key}/${deptShort}`;
	const layerKeys = [];
	for (const k of [deptKey, `industry/${industry.key}`])
		if ((catalogue.layers ?? []).some((l) => l.key === k)) layerKeys.push(k);
	if (layerKeys.length === 0) {
		const base = (catalogue.layers ?? []).find((l) => l.scope === 'base');
		if (base) layerKeys.push(base.key);
	}
	const axisValues = [];
	for (const ax of catalogue.axes ?? []) {
		for (const v of ax.values ?? []) {
			if (jaScore(hay, v.key, v.label ?? '') > 0) {
				axisValues.push({ axis: ax.key, value: v.key, why: `The request mentions ${v.label ?? v.key}.` });
				break;
			}
		}
		if (axisValues.length >= 2) break;
	}
	const evidence = [];
	let quote = null;
	let quoteSource = null;
	for (const p of passages) {
		const line = p.text
			.split(/\r?\n/)
			.map((s) => s.replace(/\s+/g, ' ').trim())
			.find((s) => s.length >= 12);
		if (line) {
			quote = line.slice(0, 140);
			quoteSource = p.source;
			break;
		}
	}
	if (!quote && request) {
		const line = request
			.split(/\r?\n/)
			.map((s) => s.replace(/\s+/g, ' ').trim())
			.find((s) => s.length >= 12);
		if (line) quote = line.slice(0, 140);
	}
	if (quote) evidence.push({ kind: 'passage', quote, ...(quoteSource ? { source: quoteSource } : {}) });
	if (layerKeys.length) evidence.push({ kind: 'layer_key', quote: layerKeys[0] });
	return JSON.stringify({
		candidates: [
			{
				industry: industry.key,
				department: deptShort,
				layer_keys: layerKeys,
				axis_values: axisValues,
				evidence,
				confidence: 0.86,
			},
		],
	});
}

/** The JSON payload inside a server tool_result/data fence (or the first JSON value in the text). */
function jaJsonIn(text) {
	const fence = /<<<tool_result\s*([\s\S]*?)\s*tool_result>>>/.exec(text);
	const body = fence ? fence[1] : String(text ?? '');
	const i = body.search(/[[{]/);
	if (i < 0) return null;
	const j = Math.max(body.lastIndexOf(']'), body.lastIndexOf('}'));
	if (j <= i) return null;
	try {
		return JSON.parse(body.slice(i, j + 1));
	} catch {
		return null;
	}
}

/**
 * A tool result is failed when it carries an error, a non-ok status, or ok:false. A successful
 * payload the server truncated at its character cap is still a success; malformed non-JSON is not.
 */
function jaToolFailed(data, raw) {
	if (data && typeof data === 'object') {
		if (data.error != null) return true;
		if (typeof data.status === 'string' && data.status !== 'ok') return true;
		if (typeof data.ok === 'boolean' && !data.ok) return true;
		return false;
	}
	const text = String(raw ?? '');
	const fence = /<<<tool_result\s*([\s\S]*)$/.exec(text);
	const body = (fence ? fence[1] : text).trim();
	if (!body) return true;
	if (/^\{\s*"error"\s*:/.test(body)) return true;
	if (/^\{\s*"status"\s*:\s*"(?:refused|error)"/.test(body)) return true;
	return !/^[[{]/.test(body);
}

/** "The answer is customer service." -> the answer text ('' when absent; only the explicit phrase counts). */
function jaAnswerFrom(text) {
	const m = /\bthe answer is\s*[:\-]?\s*([\s\S]+)$/i.exec(String(text ?? ''));
	if (!m) return '';
	return m[1].replace(/^[\s"'`]+/, '').replace(/[\s"'`.!?]+$/, '').trim();
}

/**
 * The existing job named in the admin's message from a read_job result, else the first job.
 * A tool result truncated at the server's character cap is not valid JSON: recover the job keys
 * from the raw text (`"key":"..."` / `"key": "..."`) so a review still targets a real job.
 */
function jaJobFromRead(data, adminText, raw = '') {
	let jobs = Array.isArray(data?.jobs) ? data.jobs : Array.isArray(data) ? data : [];
	if (!jobs.length && raw) {
		const text = String(raw);
		const found = [];
		const re = /"key"\s*:\s*"([^"]+)"/g;
		let m;
		while ((m = re.exec(text))) {
			if (m[1].trim()) found.push({ key: m[1].trim() });
		}
		jobs = found;
	}
	if (!jobs.length) return null;
	const lower = String(adminText ?? '').toLowerCase();
	const esc = (s) => s.replace(/[.*+?^${}()|[\]\\]/g, '\\$&');
	const byKey = jobs.find((j) => {
		if (!j || typeof j.key !== 'string' || !j.key.trim()) return false;
		return new RegExp(`(^|[^a-z0-9_])${esc(j.key.toLowerCase())}([^a-z0-9_]|$)`).test(lower);
	});
	if (byKey) return byKey;
	const byLabel = jobs.find(
		(j) => j && typeof j.label === 'string' && j.label.trim() && lower.includes(j.label.toLowerCase()),
	);
	return byLabel ?? jobs[0];
}

function jaEngine(body) {
	bump('authoring_engine');
	const system = String(body.messages?.[0]?.content ?? '');
	const reviewScope = /Session scope:\s*review\b/i.test(system);
	const msgs = (body.messages ?? [])
		.slice(1)
		.map((m) => ({ role: m.role, content: String(m.content ?? '') }));
	const userMsgs = msgs.filter((m) => m.role === 'user').map((m) => m.content);
	const toolResults = [];
	for (const c of userMsgs) {
		const m = /^TOOL RESULT for (\w+)[^\n]*\n([\s\S]*)$/.exec(c);
		if (m) {
			const data = jaJsonIn(m[2]);
			toolResults.push({ name: m[1], raw: m[2], data, ok: !jaToolFailed(data, m[2]) });
		}
	}
	const okTool = (name) => toolResults.some((t) => t.name === name && t.ok);
	const failedTool = (name) => toolResults.some((t) => t.name === name && !t.ok);
	const lastTool = toolResults.length ? toolResults[toolResults.length - 1] : null;
	let questionState = [];
	for (const c of userMsgs) {
		if (!c.startsWith('QUESTIONS IN THIS SESSION')) continue;
		// the JSON list may sit bare or inside the server's tool_result fence
		const parsed = jaJsonIn(c);
		if (Array.isArray(parsed)) questionState = parsed;
	}
	const adminMsgs = msgs.filter(
		(m) =>
			m.role === 'user' &&
			!/^(UNTRUSTED DOCUMENTS|QUESTIONS IN THIS SESSION|TOOL RESULT for |\[Earlier conversation omitted|The admin shared files without a text message)/.test(
				m.content,
			),
	);
	const lastAdmin = adminMsgs.length ? adminMsgs[adminMsgs.length - 1].content : '';
	const wantsPortfolio = /portfolio|split|combine|duplicate|overlap/i.test(lastAdmin);
	const answerText = jaAnswerFrom(lastAdmin);
	const askedQuestions = questionState.filter((q) => q && q.state === 'asked');
	// Only a review-scope session may enter the read_job -> draft_job_proposal {"job": ...} flow.
	const wantsJourneyReview =
		reviewScope &&
		(/\b(?:review|draft|generate|create|refine|improve|update)\b[^.!?]*\bjourney\b/i.test(lastAdmin) ||
			/\bjourney\s+(?:draft|review|run|refinement)\b/i.test(lastAdmin) ||
			/\breview\b[^.!?]*\b(?:existing\s+)?job\b/i.test(lastAdmin));
	const shape = (reply, tool_calls = [], complete = false) =>
		JSON.stringify({ reply, tool_calls, questions: [], complete });

	// E1: an admin chat reply (e.g. "The answer is …") resolves the open question through the tool.
	const answeredTool = toolResults.filter((t) => t.name === 'answer_question').pop();
	if (answeredTool) {
		if (answeredTool.ok) {
			return shape(
				`Thanks — I recorded your answer${answeredTool.data?.answer ? `: ${answeredTool.data.answer}` : ''}.`,
				[],
				true,
			);
		}
		return shape(
			'I could not record that answer from the chat; please answer or waive it in the Questions card.',
			[],
			false,
		);
	}
	if (answerText && askedQuestions.length > 0) {
		const askOk = toolResults.filter((t) => t.name === 'ask_question' && t.ok).pop();
		const q = askedQuestions[0];
		const qid =
			askOk?.data?.question_id ??
			askOk?.data?.id ??
			askOk?.data?.question?.id ??
			q.question_id ??
			q.id;
		const qprompt = q.prompt ?? askOk?.data?.prompt;
		const args = { answer: answerText };
		if (qid) args.question_id = String(qid);
		if (qprompt) args.prompt = String(qprompt);
		return shape('Recording your answer from the chat.', [{ tool: 'answer_question', args }], false);
	}

	if (lastTool && lastTool.name === 'analyse_portfolio') {
		if (lastTool.ok) {
			return shape(
				'I have analysed the portfolio. Any split, combine or unbound-knowledge recommendation is listed under Portfolio analysis.',
				[],
				true,
			);
		}
		return shape('I could not analyse the portfolio just now; please try again.', [], false);
	}
	if (wantsPortfolio && !toolResults.some((t) => t.name === 'analyse_portfolio')) {
		return shape('Analysing the portfolio (read-only).', [{ tool: 'analyse_portfolio', args: {} }], false);
	}

	// Review / journey draft: read the tenant's jobs, then draft proposals for the real job key from the result.
	if (wantsJourneyReview) {
		const readOk = toolResults.filter((t) => t.name === 'read_job' && t.ok).pop();
		const draftResults = toolResults.filter((t) => t.name === 'draft_job_proposal');
		const draftOk = draftResults.filter((t) => t.ok).pop();
		if (draftOk) {
			return shape(
				'I drafted the proposals for the job, including its journey draft. Review them and start the journey draft when ready.',
				[],
				true,
			);
		}
		if (draftResults.length > 0) {
			const lastDraft = draftResults[draftResults.length - 1];
			const why = lastDraft.data?.error ?? lastDraft.data?.reason ?? 'unknown error';
			return shape(`I could not draft the job proposals (${why}).`, [], false);
		}
		if (readOk) {
			const job = jaJobFromRead(readOk.data, lastAdmin, readOk.raw);
			if (!job || typeof job.key !== 'string' || !job.key.trim()) {
				return shape('I could not find an active job to review in this tenant.', [], false);
			}
			return shape(
				`Reading job ${job.key}; drafting its proposals next.`,
				[{ tool: 'draft_job_proposal', args: { job: job.key } }],
				false,
			);
		}
		if (failedTool('read_job')) {
			return shape('I could not read the tenant jobs just now; please try again.', [], false);
		}
		// Name the job in read_job when the admin's message does: the result stays under the server's
		// character cap even with many tenant jobs.
		const namedJob = /\bjob\s+([a-z][a-z0-9_]{1,62})\b/i.exec(lastAdmin);
		const readArgs = namedJob ? { job: namedJob[1] } : {};
		return shape('Reading the tenant jobs.', [{ tool: 'read_job', args: readArgs }], false);
	}

	if (okTool('classify_industry')) {
		if (okTool('ask_question')) {
			return shape(
				'I classified the request against the platform catalogue and recorded one blocking question. Answer or waive it, then ask me to draft the proposal.',
				[],
				false,
			);
		}
		if (failedTool('ask_question')) {
			return shape('I classified the request but could not record my question; please try again.', [], false);
		}
		return shape('I classified the request. Before drafting I need one answer.', [
			{
				tool: 'ask_question',
				args: {
					prompt: 'Should customer support be the primary department for this job?',
					field: 'department',
					blocking: true,
				},
			},
		]);
	}
	if (failedTool('classify_industry')) {
		return shape('I could not classify the request just now; please try again.', [], false);
	}
	if (okTool('draft_job_proposal')) {
		return shape(
			'The job proposal is ready. Review its fields and provenance, then accept it to create the job.',
			[],
			true,
		);
	}
	if (failedTool('draft_job_proposal')) {
		return shape('I could not draft the job proposal just now; please try again.', [], false);
	}
	if (questionState.length > 0) {
		const stillOpen = questionState.some((q) => q && q.state === 'asked');
		const resolved = questionState.some((q) => q && (q.state === 'answered' || q.state === 'waived'));
		if (stillOpen || !resolved)
			return shape(
				'One blocking question is still open. Answer it or waive it, then ask me to draft the proposal.',
				[],
				false,
			);
		return shape(
			'Drafting the job proposal from the classification and the platform catalogue.',
			[{ tool: 'draft_job_proposal', args: {} }],
			false,
		);
	}
	return shape('Let me classify the request against the platform catalogue first.', [
		{ tool: 'classify_industry', args: {} },
	]);
}

function contentFor(body) {
	const system = String(body.messages?.[0]?.content ?? '');
	if (system.includes('You are the Job Authoring Assistant')) return jaEngine(body);
	if (system.includes("You classify a tenant admin's request")) return jaClassify(body);
	if (system.includes('[task qualify]') || body.response_format?.json_schema?.name === 'qualify') {
		bump('qualify');
		return qualify(body);
	}
	if (system.includes('[task answer]')) {
		bump('answer');
		return answer(system, String(body.messages?.[1]?.content ?? ''));
	}
	if (system.includes('[task assistant]')) {
		bump('assistant');
		return 'I can help with that. Here is what I found in the case.';
	}
	bump('other');
	return 'Thanks for your message. A colleague will follow up shortly.';
}

function laya(body) {
	const answers = {};
	for (const [key, q] of Object.entries(body.questions ?? {})) {
		const options = q.criteria && !Array.isArray(q.criteria) ? Object.keys(q.criteria) : [];
		if (q.type === 'choice' && options.length) {
			const choice = options.find((o) => o === 'none') ?? options[0];
			answers[key] = { choice, confidence: 0.9, probabilities: { [choice]: 0.9 } };
		} else if (q.type === 'score') answers[key] = { score: 0, confidence: 0.9, probabilities: { 0: 0.9 } };
		else answers[key] = { noul: false, confidence: 0.9 };
	}
	bump('laya');
	return { model: 'laya-fake-1', answers, usage: { input_tokens: 40, output_tokens: 4 } };
}

async function readJson(req) {
	const chunks = [];
	for await (const c of req) chunks.push(c);
	try {
		return JSON.parse(Buffer.concat(chunks).toString() || '{}');
	} catch {
		return {};
	}
}
const send = (res, status, body) => {
	res.writeHead(status, { 'content-type': 'application/json' });
	res.end(JSON.stringify(body));
};

function stream(res, content) {
	res.writeHead(200, { 'content-type': 'text/event-stream', 'cache-control': 'no-cache' });
	const chunk = (delta, finish = null, extra = {}) =>
		`data: ${JSON.stringify({ id: 'kc-fake', object: 'chat.completion.chunk', model: 'kc-fake-llm', choices: [{ index: 0, delta, finish_reason: finish }], ...extra })}\n\n`;
	for (const w of content.split(/(?<= )/)) res.write(chunk({ content: w }));
	res.write(chunk({}, 'stop'));
	res.write(
		`data: ${JSON.stringify({ id: 'kc-fake', object: 'chat.completion.chunk', model: 'kc-fake-llm', choices: [], usage: { prompt_tokens: 100, completion_tokens: 20, total_tokens: 120 } })}\n\n`,
	);
	res.end('data: [DONE]\n\n');
}

createServer(async (req, res) => {
	const path = new URL(req.url, 'http://x').pathname;
	if (req.method === 'GET' && path === '/health') return send(res, 200, { ok: true });
	if (req.method === 'GET' && path === '/__calls') return send(res, 200, { calls, decisions });
	if (req.method === 'GET' && path.endsWith('/models'))
		return send(res, 200, { object: 'list', data: [{ id: 'local-llm', object: 'model' }] });
	if (BUNDLE_SECRET && req.method === 'POST' && path.endsWith('/chat/completions') && !verifyBundleToken(BUNDLE_SECRET, bearerOf(req), 'inference-router')) {
		res.writeHead(401, { 'content-type': 'application/json' });
		return res.end(JSON.stringify({ error: { code: 'unauthorized', message: 'invalid licence token' } }));
	}
	if (req.method === 'POST' && path.endsWith('/chat/completions')) {
		const b = await readJson(req);
		const content = contentFor(b);
		if (b.stream) return stream(res, content);
		return send(res, 200, {
			id: 'kc-fake',
			object: 'chat.completion',
			model: b.model ?? 'local-llm',
			choices: [{ index: 0, message: { role: 'assistant', content }, finish_reason: 'stop' }],
			usage: { prompt_tokens: 100, completion_tokens: 20, total_tokens: 120 },
		});
	}
	if (req.method === 'POST' && path.endsWith('/systemone')) return send(res, 200, laya(await readJson(req)));
	send(res, 404, { error: 'not_found', path });
}).listen(PORT, '127.0.0.1', () => console.log(`kc-fake-llm listening on http://127.0.0.1:${PORT}`));

// A safe, minimal markdown subset for chat transcripts (model answers carry `**bold**`, headings, lists, tables,
// links). The text is parsed into a plain node tree that Markdown.svelte renders with ordinary elements and text
// interpolation — never {@html} — so a `<script>` in a message stays text. The same subset is rendered by the
// public webchat widget (crates/agent-api/src/channels/webchat_markdown.js). Subset: paragraphs and line breaks,
// `#`–`####` headings, `**bold**`, `*italic*`/`_italic_`, `~~strike~~`, `` `code` ``, `-`/`*`/`•` and `1.` lists,
// fenced code blocks, `>` blockquotes, `---` rules, GFM pipe tables, `[label](https://…)` and bare https/bare-host
// links. Any other scheme (http:, javascript:, data:) stays text.

export type MdInline =
	| { t: 'text'; v: string }
	| { t: 'strong'; c: MdInline[] }
	| { t: 'em'; c: MdInline[] }
	| { t: 'strike'; c: MdInline[] }
	| { t: 'code'; v: string }
	| { t: 'link'; href: string; c: MdInline[] };

export type MdAlign = 'left' | 'center' | 'right' | null;

/** A paragraph's lines are joined with line breaks; a list item is one line. */
export type MdBlock =
	| { t: 'p'; lines: MdInline[][] }
	| { t: 'heading'; level: number; c: MdInline[] }
	| { t: 'ul'; items: MdInline[][] }
	| { t: 'ol'; start: number; items: MdInline[][] }
	| { t: 'code'; lang: string; text: string }
	| { t: 'quote'; blocks: MdBlock[] }
	| { t: 'hr' }
	| { t: 'table'; align: MdAlign[]; header: MdInline[][]; rows: MdInline[][][] };

const BARE = String.raw`((?:[a-z0-9](?:[a-z0-9-]*[a-z0-9])?\.)+(?:com|net|org|io|ai|dev|app|co|nl|de|be|uk|eu|info|me|xyz|cloud|shop|so|gg)(?![a-z0-9-])(?:\/[^\s<>()]*[^\s<>().,;:!?'"])?)`;
const INLINE = new RegExp(
	String.raw`\*\*([^\s*](?:[^*]*[^\s*])?)\*\*` + // 1 strong
		String.raw`|~~([^\s~](?:[^~]*[^\s~])?)~~` + // 2 strike
		String.raw`|\x60([^\x60\n]+)\x60` + // 3 code
		String.raw`|\[([^\]\n]+)\]\((https:\/\/[^\s()]+)\)` + // 4 label, 5 href
		String.raw`|(https:\/\/[^\s<>()]*[^\s<>().,;:!?'"])` + // 6 bare https
		String.raw`|\*([^\s*](?:[^*]*[^\s*])?)\*` + // 7 em *
		String.raw`|(^|[^A-Za-z0-9_])_([^\s_](?:[^_]*[^\s_])?)_(?![A-Za-z0-9])` + // 8 prefix, 9 em _
		'|' +
		BARE, // 10 bare host
	'gi',
);

/** The URL when it is a well-formed https URL, else null. */
export function safeHref(raw: string): string | null {
	try {
		const u = new URL(raw);
		return u.protocol === 'https:' ? u.href : null;
	} catch {
		return null;
	}
}

export function parseInline(s: string): MdInline[] {
	const out: MdInline[] = [];
	const text = (v: string) => {
		if (!v) return;
		const last = out[out.length - 1];
		if (last?.t === 'text') last.v += v;
		else out.push({ t: 'text', v });
	};
	let at = 0;
	const re = new RegExp(INLINE.source, 'gi');
	let m: RegExpExecArray | null;
	while ((m = re.exec(s))) {
		if (m.index > at) text(s.slice(at, m.index));
		at = m.index + m[0].length;
		if (m[1] !== undefined) out.push({ t: 'strong', c: parseInline(m[1]) });
		else if (m[2] !== undefined) out.push({ t: 'strike', c: parseInline(m[2]) });
		else if (m[3] !== undefined) out.push({ t: 'code', v: m[3] });
		else if (m[4] !== undefined) {
			const href = safeHref(m[5]!);
			if (href) out.push({ t: 'link', href, c: parseInline(m[4]) });
			else text(m[0]);
		} else if (m[6] !== undefined) {
			const href = safeHref(m[6]);
			if (href) out.push({ t: 'link', href, c: [{ t: 'text', v: m[6] }] });
			else text(m[0]);
		} else if (m[7] !== undefined) out.push({ t: 'em', c: parseInline(m[7]) });
		else if (m[9] !== undefined) {
			if (m[8]) text(m[8]);
			out.push({ t: 'em', c: parseInline(m[9]) });
		} else if (m[10] !== undefined) {
			const before = m.index > 0 ? s.charAt(m.index - 1) : '';
			if (!/[@\w.-]/.test(before)) {
				const href = safeHref('https://' + m[10]);
				if (href) out.push({ t: 'link', href, c: [{ t: 'text', v: m[10] }] });
				else text(m[0]);
			} else text(m[0]);
		}
	}
	if (at < s.length) text(s.slice(at));
	return out;
}

const FENCE = /^\s*(`{3,}|~{3,})\s*([\w+.#-]*)\s*$/;
const HR = /^\s*([-*_])(?:\s*\1){2,}\s*$/;
const HEADING = /^\s*(#{1,6})\s+(.*?)\s*#*\s*$/;
const BQ = /^\s*>\s?(.*)$/;
const UL = /^\s*[-*•]\s+(.*)$/;
const OL = /^\s*(\d{1,4})[.)]\s+(.*)$/;
const SEP_CELL = /^:?-+:?$/;

/** Split one pipe-table row into trimmed cells; `\|` stays a literal pipe. */
function splitRow(line: string): string[] {
	let s = line.trim();
	if (s.charAt(0) === '|') s = s.slice(1);
	if (s.charAt(s.length - 1) === '|') s = s.slice(0, -1);
	const cells: string[] = [];
	let cur = '';
	for (let i = 0; i < s.length; i++) {
		const ch = s.charAt(i);
		if (ch === '\\' && s.charAt(i + 1) === '|') {
			cur += '|';
			i++;
		} else if (ch === '|') {
			cells.push(cur.trim());
			cur = '';
		} else {
			cur += ch;
		}
	}
	cells.push(cur.trim());
	return cells;
}

function alignOf(cell: string): MdAlign {
	const l = cell.charAt(0) === ':';
	const r = cell.charAt(cell.length - 1) === ':';
	return l && r ? 'center' : r ? 'right' : l ? 'left' : null;
}

function tableAt(lines: string[], i: number): { block: MdBlock; next: number } | null {
	if (i + 1 >= lines.length) return null;
	if (lines[i]!.indexOf('|') < 0 || lines[i + 1]!.indexOf('|') < 0) return null;
	const header = splitRow(lines[i]!);
	const sep = splitRow(lines[i + 1]!);
	if (!header.length || header.length !== sep.length) return null;
	const align: MdAlign[] = [];
	for (let c = 0; c < sep.length; c++) {
		if (!SEP_CELL.test(sep[c]!)) return null;
		align.push(alignOf(sep[c]!));
	}
	const rows: MdInline[][][] = [];
	let j = i + 2;
	while (j < lines.length && lines[j]!.trim() && lines[j]!.indexOf('|') >= 0) {
		const cells = splitRow(lines[j]!);
		const row: MdInline[][] = [];
		for (let k = 0; k < header.length; k++) row.push(parseInline(cells[k] || ''));
		rows.push(row);
		j++;
	}
	return {
		block: { t: 'table', align, header: header.map((h) => parseInline(h)), rows },
		next: j,
	};
}

function startsBlock(lines: string[], i: number): boolean {
	const line = lines[i]!;
	return (
		FENCE.test(line) ||
		HR.test(line) ||
		HEADING.test(line) ||
		BQ.test(line) ||
		UL.test(line) ||
		OL.test(line) ||
		tableAt(lines, i) !== null
	);
}

export function parseMarkdown(src: string): MdBlock[] {
	const lines = String(src ?? '')
		.replace(/\r\n?/g, '\n')
		.split('\n');
	const blocks: MdBlock[] = [];
	let i = 0;
	while (i < lines.length) {
		const line = lines[i]!;
		if (!line.trim()) {
			i++;
			continue;
		}
		const fm = FENCE.exec(line);
		if (fm) {
			const ch = fm[1]!.charAt(0);
			const close = new RegExp('^\\s*' + (ch === '`' ? '`' : '~') + '{' + fm[1]!.length + ',}\\s*$');
			const buf: string[] = [];
			i++;
			while (i < lines.length) {
				if (close.test(lines[i]!)) {
					i++;
					break;
				}
				buf.push(lines[i]!);
				i++;
			}
			blocks.push({ t: 'code', lang: fm[2] || '', text: buf.join('\n') });
			continue;
		}
		if (HR.test(line)) {
			blocks.push({ t: 'hr' });
			i++;
			continue;
		}
		const hm = HEADING.exec(line);
		if (hm) {
			blocks.push({ t: 'heading', level: Math.min(hm[1]!.length, 4), c: parseInline(hm[2]!) });
			i++;
			continue;
		}
		const tb = tableAt(lines, i);
		if (tb) {
			blocks.push(tb.block);
			i = tb.next;
			continue;
		}
		if (BQ.test(line)) {
			const quoted: string[] = [];
			while (i < lines.length && BQ.test(lines[i]!)) {
				quoted.push(BQ.exec(lines[i]!)![1]!);
				i++;
			}
			blocks.push({ t: 'quote', blocks: parseMarkdown(quoted.join('\n')) });
			continue;
		}
		const ul = UL.exec(line);
		const ol = ul ? null : OL.exec(line);
		if (ul || ol) {
			const ordered = !!ol;
			const start = ordered ? Number(ol![1]) : 1;
			const items: MdInline[][] = [];
			while (i < lines.length) {
				const u2 = ordered ? null : UL.exec(lines[i]!);
				const o2 = ordered ? OL.exec(lines[i]!) : null;
				if (ordered ? !o2 : !u2) break;
				items.push(parseInline(ordered ? o2![2]! : u2![1]!));
				i++;
			}
			blocks.push(ordered ? { t: 'ol', start, items } : { t: 'ul', items });
			continue;
		}
		const plines: MdInline[][] = [];
		do {
			plines.push(parseInline(lines[i]!));
			i++;
		} while (i < lines.length && lines[i]!.trim() && !startsBlock(lines, i));
		blocks.push({ t: 'p', lines: plines });
	}
	return blocks;
}

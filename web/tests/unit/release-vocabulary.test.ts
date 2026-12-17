// The release flow is "Review release" → "Approve release" → "Go live" (J14/J15). A job-design page that still
// says "Review & publish" or "Approve & release" contradicts that two-step flow. Guard user-visible source lines in
// web/src; comment lines are not user-visible and are skipped, so a doc comment may still describe the old wording.
import { readdirSync, readFileSync, statSync } from 'node:fs';
import { join, sep } from 'node:path';
import { describe, expect, it } from 'vitest';

function walk(dir: string): string[] {
	return readdirSync(dir).flatMap((name) => {
		const p = join(dir, name);
		return statSync(p).isDirectory() ? walk(p) : [p];
	});
}

const STALE = [
	/\breview\s*(?:&\s*(?:amp;\s*)?|and\s+)publish\b/i,
	/\bapprove\s*(?:&\s*(?:amp;\s*)?|and\s+)release\b/i,
];

const COMMENT_LINE = /^\s*(?:\/\/|\/\*|\*|<!--)/;

function isStaleLine(line: string): boolean {
	if (COMMENT_LINE.test(line)) return false;
	return STALE.some((re) => re.test(line));
}

describe('release vocabulary guard', () => {
	const files = walk('src')
		.filter((f) => /\.(ts|js|svelte)$/.test(f))
		.map((f) => f.split(sep).join('/'));

	it('scans the source tree', () => {
		expect(files.length).toBeGreaterThan(200);
	});

	it('catches the stale literals (guard self-check)', () => {
		expect(isStaleLine('<a>Review &amp; publish</a>')).toBe(true);
		expect(isStaleLine('<a>Review & publish</a>')).toBe(true);
		expect(isStaleLine('<a>review &amp; publish</a>')).toBe(true);
		expect(isStaleLine('<a>Approve &amp; release</a>')).toBe(true);
		expect(isStaleLine('<a>Approve & release</a>')).toBe(true);
		expect(isStaleLine('<a>Review release</a> · <a>Approve release</a> · Go live')).toBe(false);
		expect(isStaleLine('// Review &amp; publish was the old wording')).toBe(false);
	});

	it('no user-visible source line uses the stale release vocabulary', () => {
		const hits: string[] = [];
		for (const f of files) {
			const lines = readFileSync(f, 'utf8').split('\n');
			lines.forEach((line, i) => {
				if (isStaleLine(line)) hits.push(`${f}:${i + 1}: ${line.trim()}`);
			});
		}
		expect(hits).toEqual([]);
	});
});

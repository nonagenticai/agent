// The console half of the reply scrub: the same corpus as the Rust tests and the Lean model
// (proof/vectors/agent-vectors.json), so a change on either side fails here too.
import { readFileSync } from 'node:fs';
import { join } from 'node:path';
import { describe, expect, it } from 'vitest';
import { answerText, unescapedNewlines, withoutCitationMarkers } from '$lib/format';

const corpus = JSON.parse(readFileSync(join('..', 'proof', 'vectors', 'agent-vectors.json'), 'utf8')) as {
	scrub: { text: string; max: number; expected: string }[];
};

describe('the answer-text scrub', () => {
	it('matches the shared proof corpus', () => {
		for (const c of corpus.scrub) {
			expect(withoutCitationMarkers(unescapedNewlines(c.text), c.max), c.text).toBe(c.expected);
		}
	});

	it('leaves prose brackets alone and only unescapes when no source bound exists', () => {
		expect(withoutCitationMarkers('[2026] stays', 2)).toBe('[2026] stays');
		expect(answerText('a [1] stays\\nnext')).toBe('a [1] stays\nnext');
		expect(answerText('a [1] goes\\nnext', 1)).toBe('a goes\nnext');
	});
});

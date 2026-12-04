// R3-006: the agent app's CSP allowed 'unsafe-inline' in style-src, so an injected <style> element was
// accepted. Inline style ELEMENTS are now refused (kit nonces the ones it renders); dynamic style
// ATTRIBUTES keep working through style-src-attr, the only place 'unsafe-inline' remains, because CSP
// has no nonce/hash mechanism for attribute values. script-src stays strict so kit appends the
// per-request nonce.
import { describe, expect, it } from 'vitest';
import { CSP_DIRECTIVES } from '../../csp-directives';

describe('CSP directives (R3-006)', () => {
	it('refuses inline style elements but keeps style attributes working', () => {
		const style = CSP_DIRECTIVES['style-src'] ?? [];
		expect(style).not.toContain('unsafe-inline');
		expect(style).toContain('self');
		expect(style).toContain('https://fonts.googleapis.com');
		expect(CSP_DIRECTIVES['style-src-attr']).toEqual(['unsafe-inline']);
	});

	it('keeps script-src strict so kit adds the per-request nonce', () => {
		expect(CSP_DIRECTIVES['script-src']).toEqual(['self']);
		expect(CSP_DIRECTIVES['default-src']).toEqual(['self']);
	});
});

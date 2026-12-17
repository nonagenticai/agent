// D132 (web half): the create drawer sends profile / region / languages, a null profile is pre-selected with the
// D132.1 default, the selection editor is reachable without an error, the company page carries languages.
import { describe, expect, it } from 'vitest';
import { LANGUAGE_LABEL } from '../../src/lib/api/types/core';
import { defaultProfile, profileChoices } from '../../src/lib/tenant/profile-default';

describe('D132.1 default profile', () => {
	const ps = [
		{ key: 'a', label: 'A', industry: 'retail' },
		{ key: 'b', label: 'B', industry: 'utilities' },
		{ key: 'c', label: 'C', industry: null },
		{ key: 'd', label: 'D', industry: 'utilities' },
	];
	it('the only profile of the industry, else the only industry-less, else none', () => {
		expect(defaultProfile(ps, 'retail')).toBe('a');
		expect(defaultProfile(ps, 'utilities')).toBeNull();
		expect(defaultProfile(ps, 'telecom')).toBe('c');
		expect(defaultProfile(ps.slice(0, 2), 'telecom')).toBeNull();
		expect(profileChoices(ps, 'utilities').map((p) => p.key)).toEqual(['b', 'c', 'd']);
	});
});

describe('D59 language vocabulary', () => {
	it('offers the 10 webchat locales in the stable platform order', () => {
		expect(Object.keys(LANGUAGE_LABEL)).toEqual(['nl', 'en', 'fr', 'de', 'es', 'pl', 'ar', 'he', 'zh', 'ru']);
		expect(LANGUAGE_LABEL.es).toBe('Spanish');
		expect(LANGUAGE_LABEL.ar).toBe('Arabic');
		expect(LANGUAGE_LABEL.he).toBe('Hebrew');
		expect(LANGUAGE_LABEL.zh).toBe('Chinese');
		expect(LANGUAGE_LABEL.ru).toBe('Russian');
	});
});

// The transcript markdown subset ($lib/markdown + Markdown.svelte): a node tree rendered without {@html}, so HTML in
// a message stays text and only https links become anchors.
import { cleanup, render } from '@testing-library/svelte';
import { afterEach, describe, expect, it } from 'vitest';
import { parseInline, parseMarkdown, safeHref } from '../../src/lib/markdown';
import Markdown from '../../src/lib/ui/Markdown.svelte';

afterEach(() => cleanup());

describe('markdown subset', () => {
	it('parses bold, italic, strike, code and links into nodes', () => {
		expect(parseInline('**Order** ships *soon*, run `track`')).toEqual([
			{ t: 'strong', c: [{ t: 'text', v: 'Order' }] },
			{ t: 'text', v: ' ships ' },
			{ t: 'em', c: [{ t: 'text', v: 'soon' }] },
			{ t: 'text', v: ', run ' },
			{ t: 'code', v: 'track' },
		]);
		expect(parseInline('*profound* and _order_ ~~old~~')).toEqual([
			{ t: 'em', c: [{ t: 'text', v: 'profound' }] },
			{ t: 'text', v: ' and ' },
			{ t: 'em', c: [{ t: 'text', v: 'order' }] },
			{ t: 'text', v: ' ' },
			{ t: 'strike', c: [{ t: 'text', v: 'old' }] },
		]);
		expect(parseInline('see https://x.example/a.')).toEqual([
			{ t: 'text', v: 'see ' },
			{ t: 'link', href: 'https://x.example/a', c: [{ t: 'text', v: 'https://x.example/a' }] },
			{ t: 'text', v: '.' },
		]);
		expect(parseInline('[a](javascript:alert(1)) [b](http://x.example)')).toEqual([
			{ t: 'text', v: '[a](javascript:alert(1)) [b](http://x.example)' },
		]);
		expect(safeHref('data:text/html,x')).toBeNull();
	});

	it('groups paragraphs, line breaks, lists, headings and tables', () => {
		const b = parseMarkdown(
			'Hi\nthere\n\n- one\n* two\n\n3. three\n4. four\n\n## Next\n\n| A | B |\n| --- | ---: |\n| **x** | y |',
		);
		expect(b.map((x) => x.t)).toEqual(['p', 'ul', 'ol', 'heading', 'table']);
		expect(b[0]).toMatchObject({ t: 'p', lines: [[{ v: 'Hi' }], [{ v: 'there' }]] });
		expect(b[2]).toMatchObject({ t: 'ol', start: 3 });
		expect(b[3]).toEqual({
			t: 'heading',
			level: 2,
			c: [{ t: 'text', v: 'Next' }],
		});
		expect(b[4]).toMatchObject({
			t: 'table',
			align: [null, 'right'],
			header: [[{ t: 'text', v: 'A' }], [{ t: 'text', v: 'B' }]],
		});
	});

	it('parses fenced code, quotes and rules', () => {
		const b = parseMarkdown('```html\n<b>raw</b>\n```\n\n> quoted **text**\n\n---');
		expect(b).toEqual([
			{ t: 'code', lang: 'html', text: '<b>raw</b>' },
			{
				t: 'quote',
				blocks: [
					{
						t: 'p',
						lines: [
							[
								{ t: 'text', v: 'quoted ' },
								{ t: 'strong', c: [{ t: 'text', v: 'text' }] },
							],
						],
					},
				],
			},
			{ t: 'hr' },
		]);
	});

	it('markdown_renders_html_as_text', () => {
		const { container } = render(Markdown, {
			text: '**Bold** <script>window.__md=1</script>\n- [Track](https://shop.example.com/t)\n- <img src=x onerror="window.__md=1">\n\n## Heading\n\n| A |\n| --- |\n| `<i>x</i>` |',
		});
		expect(container.querySelector('strong')?.textContent).toBe('Bold');
		expect(container.querySelector('script, img')).toBeNull();
		expect(container.textContent).toContain('<script>window.__md=1</script>');
		expect(container.textContent).toContain('<img src=x onerror="window.__md=1">');
		expect(container.querySelector('h2')?.textContent).toBe('Heading');
		const cell = container.querySelector('td code');
		expect(cell?.textContent).toBe('<i>x</i>');
		expect(container.querySelector('td i')).toBeNull();
		const a = container.querySelector('a')!;
		expect(a.getAttribute('href')).toBe('https://shop.example.com/t');
		expect(a.getAttribute('rel')).toBe('noopener noreferrer');
		expect(a.getAttribute('target')).toBe('_blank');
		expect((window as unknown as { __md?: number }).__md).toBeUndefined();
	});
});

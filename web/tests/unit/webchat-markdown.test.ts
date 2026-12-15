// The public webchat widget's Markdown renderer (crates/agent-api/src/channels/webchat_markdown.js) — the one the
// edge serves concatenated before webchat_widget.js. Same subset as $lib/markdown, built as DOM nodes only.
import { describe, expect, it } from 'vitest';

await import('../../../crates/agent-api/src/channels/webchat_markdown.js');

type Node = { t: string; [k: string]: unknown };
const MD = (
	globalThis as unknown as {
		NonAgenticWebchatMarkdown: {
			safeHref(raw: string): string | null;
			parseInline(s: string): Node[];
			parseMarkdown(s: string): Node[];
			renderMarkdown(doc: Document, box: Element, text: string): Element;
		};
	}
).NonAgenticWebchatMarkdown;

const ANSWER = [
	'## The Haystack Syndrome and Conveyor',
	'',
	"The connection comes from Goldratt's warning in *The Haystack Syndrome*: **data is not information until a question answers it**. Conveyor takes this idea and makes it operational — it counts the corpus, then asks it a question (nonagentic.ai/blog/series/origins).",
	'',
	'### How the classical concept maps to conveyor',
	'',
	'The comparison table from the blog lays out the differences clearly (nonagentic.ai/blog/data-is-not-information):',
	'',
	'- **Data**: In the classical account, data is records and sensor readings in an ocean that grows faster than anyone can read. In conveyor, data becomes documents in a retrieval store, counted after each refresh. The "ocean" is made of documents rather than process measurements, but volume is still the thing counted first.',
	'',
	'| Concept | Classical | Conveyor |',
	'| --- | --- | ---: |',
	'| **Data** | records and readings | documents counted after each refresh |',
	'| ~~Information~~ | answers a question | the question is asked of the corpus |',
	'',
	'> A quote with `code` and a [link](https://nonagentic.ai/blog).',
	'',
	'---',
	'',
	'```json',
	'{"concept": "<data>"}',
	'```',
].join('\n');

function render(text: string): HTMLElement {
	const box = document.createElement('div');
	MD.renderMarkdown(document, box, text);
	return box;
}

describe('webchat widget markdown', () => {
	it('parses the inline subset and keeps unsafe links out', () => {
		expect(MD.parseInline('**Order** ships *soon*, _really_, ~~old~~ and `track`')).toEqual([
			{ t: 'strong', c: [{ t: 'text', v: 'Order' }] },
			{ t: 'text', v: ' ships ' },
			{ t: 'em', c: [{ t: 'text', v: 'soon' }] },
			{ t: 'text', v: ', ' },
			{ t: 'em', c: [{ t: 'text', v: 'really' }] },
			{ t: 'text', v: ', ' },
			{ t: 'strike', c: [{ t: 'text', v: 'old' }] },
			{ t: 'text', v: ' and ' },
			{ t: 'code', v: 'track' },
		]);
		expect(MD.parseInline('ops@acme.example is not a link')).toEqual([
			{ t: 'text', v: 'ops@acme.example is not a link' },
		]);
		expect(MD.parseInline('[x](javascript:alert(1))')).toEqual([
			{ t: 'text', v: '[x](javascript:alert(1))' },
		]);
		expect(MD.safeHref('http://example.com')).toBeNull();
	});

	it('renders the website answer as headings, lists, links and a table', () => {
		const box = render(ANSWER);
		expect(box.querySelectorAll('h2')).toHaveLength(1);
		expect(box.querySelector('h2')?.textContent).toBe('The Haystack Syndrome and Conveyor');
		expect(box.querySelector('h3')?.textContent).toBe('How the classical concept maps to conveyor');
		expect(box.querySelector('strong')?.textContent).toBe(
			'data is not information until a question answers it',
		);
		expect(box.querySelector('li strong')?.textContent).toBe('Data');
		const links = [...box.querySelectorAll('a')];
		expect(links.map((a) => a.getAttribute('href'))).toEqual([
			'https://nonagentic.ai/blog/series/origins',
			'https://nonagentic.ai/blog/data-is-not-information',
			'https://nonagentic.ai/blog',
		]);
		expect(links.every((a) => a.getAttribute('rel') === 'noopener noreferrer')).toBe(true);
		const table = box.querySelector('table')!;
		expect([...table.querySelectorAll('th')].map((th) => th.textContent)).toEqual([
			'Concept',
			'Classical',
			'Conveyor',
		]);
		expect(table.querySelector('th')?.parentElement?.parentElement?.tagName).toBe('THEAD');
		expect(table.querySelectorAll('tbody tr')).toHaveLength(2);
		expect(table.querySelector('tbody td strong')?.textContent).toBe('Data');
		expect(table.querySelector('th.al-right')).not.toBeNull();
		expect(box.querySelector('table')?.parentElement?.className).toBe('table-wrap');
		expect(box.querySelector('blockquote code')?.textContent).toBe('code');
		expect(box.querySelector('hr')).not.toBeNull();
		expect(box.querySelector('pre code')?.textContent).toBe('{"concept": "<data>"}');
		expect(box.querySelector('del')?.textContent).toBe('Information');
	});

	it('keeps raw HTML and images as text and never creates a script or event handler', () => {
		const box = render(
			'**Bold** <script>window.__wc=1</script> <img src=x onerror="window.__wc=1">\n\n```html\n<b>raw</b>\n```',
		);
		expect(box.querySelector('script, img, b')).toBeNull();
		expect(box.textContent).toContain('<script>window.__wc=1</script>');
		expect(box.querySelector('pre code')?.textContent).toBe('<b>raw</b>');
		expect((window as unknown as { __wc?: number }).__wc).toBeUndefined();
	});
});

import adapter from '@sveltejs/adapter-node';
import { sveltekit } from '@sveltejs/kit/vite';
import { vitePreprocess } from '@sveltejs/vite-plugin-svelte';
import { defineConfig } from 'vitest/config';

export default defineConfig({
	plugins: [
		// SvelteKit configuration lives here since kit 3 — `svelte.config.js` is no
		// longer supported (https://svelte.dev/e/kit/config_file_unsupported).
		sveltekit({
			// Kit 3 removed the built-in `$lib` alias (https://svelte.dev/e/kit/module_removed_lib);
			// this is kit's own documented compatibility path, avoiding a repo-wide rewrite
			// to `#lib` subpath imports.
			alias: { $lib: 'src/lib' },
			preprocess: vitePreprocess(),
			adapter: adapter({ out: 'build' }),
			// Enforcing CSP (phase 2). Kit augments `script-src` with a nonce on server-rendered
			// pages; `src/app.html`'s theme script carries `%sveltekit.nonce%`. The kit directive
			// set carries no `report-uri`/`report-to`; the gateway's Report-Only header (pointed at
			// https://csp.nonagentic.ai/csp-report) still reports every violation.
			csp: {
				mode: 'auto',
				directives: {
					'default-src': ['self'],
					'script-src': ['self'],
					// Font stylesheet from Google Fonts (`src/app.html`); kit leaves
					// `unsafe-inline` intact because no style nonce is used.
					'style-src': ['self', 'unsafe-inline', 'https://fonts.googleapis.com'],
					'font-src': ['self', 'data:', 'https://fonts.gstatic.com'],
					// `blob:`: support attachments are fetched with the bearer, then shown from
					// `URL.createObjectURL` (`src/lib/support/ui/AttachmentView.svelte`).
					'img-src': ['self', 'data:', 'blob:'],
					// keycloak-js exchanges the PKCE code and refreshes tokens with `fetch()` against
					// the realm URL (default `https://auth.nonagentic.ai`, `src/lib/auth/config.ts`).
					'connect-src': ['self', 'https://auth.nonagentic.ai'],
					'worker-src': ['self', 'blob:'],
					'object-src': ['none'],
					'base-uri': ['self'],
					'frame-ancestors': ['self'],
					'form-action': ['self'],
				},
			},
		}),
	],
	// Local live runs only (scripts/local/b8-acceptance.sh): the app calls same-origin /api, which production's
	// ingress routes to agent-api. Unset everywhere else, so builds and the CI e2e servers are unchanged.
	server: process.env.AGENT_API_PROXY
		? { proxy: { '/api': { target: process.env.AGENT_API_PROXY, changeOrigin: false } } }
		: undefined,
	test: {
		environment: 'jsdom',
		include: ['tests/unit/**/*.test.ts'],
		setupFiles: [],
	},
	resolve: process.env.VITEST ? { conditions: ['browser'] } : undefined,
});

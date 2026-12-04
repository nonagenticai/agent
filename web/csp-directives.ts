import type { Config } from '@sveltejs/kit/vite';

// The directive map's public type, taken from the plugin's own config type: kit
// exports `Config` but not the `Csp` namespace, so this is the documented path.
type CspDirectives = NonNullable<NonNullable<Config['csp']>['directives']>;

/**
 * The agent web app's Content-Security-Policy directives (R3-006).
 *
 * Kept outside `vite.config.ts` so the policy can be unit-tested without loading
 * the Vite/SvelteKit plugin graph.
 *
 * `style-src` carries no 'unsafe-inline': an injected `<style>` element is the
 * higher-impact CSS vector (attribute-selector data exfiltration), so inline style
 * ELEMENTS are refused, and kit nonces the ones it renders. Style ATTRIBUTES are a
 * separate directive (`style-src-attr`): the app renders dynamic attributes (bar
 * widths, meter fills, custom properties) in SSR, and CSP has no nonce or hash
 * mechanism for attributes — their values change per row, so they cannot be hashed.
 * Allowing 'unsafe-inline' only in `style-src-attr` narrows the policy to that
 * weaker vector without breaking layout. Removing it as well needs a client-only
 * styling refactor (attributes applied after hydration), not a CSP change.
 *
 * `script-src` stays `self` so kit appends the per-request nonce; `src/app.html`'s
 * theme script carries `%sveltekit.nonce%`.
 */
export const CSP_DIRECTIVES: CspDirectives = {
	'default-src': ['self'],
	'script-src': ['self'],
	// Google Fonts stylesheet (`src/app.html`).
	'style-src': ['self', 'https://fonts.googleapis.com'],
	// Inline style attributes only; see the header comment.
	'style-src-attr': ['unsafe-inline'],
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
};

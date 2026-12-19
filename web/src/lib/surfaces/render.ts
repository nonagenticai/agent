// A self-contained A2UI 1.0 surface renderer for the console preview.
//
// It mirrors the public widget's `webchat_surface.js` (crates/agent-api/src/channels/webchat_surface.js, added by
// the widget lane): Basic Catalog components built as DOM nodes only (createElement/textContent, never innerHTML),
// `@path` bindings resolved against the data model, literal http(s) URLs only, action contexts resolved and handed
// to `onAction`. The admin preview imports this TS module rather than the Rust-served asset, so the console builds
// and tests without the edge bundle.
import type { SurfaceSlot } from '../api/types/interaction';
import {
	childrenOf,
	indexComponents,
	isObject,
	pointer,
	resolveValue,
	safeUrl,
	setPointer,
	textOf,
	type JsonObject,
} from './template';

export interface SurfaceAction {
	surfaceId: string;
	name: string;
	sourceComponentId: string;
	context: Record<string, unknown>;
	userMessage: string;
}

export interface RenderOpts {
	onAction?: (action: SurfaceAction) => void;
	onDataChange?: (surfaceId: string) => void;
}

/** One live surface's current state, ready for [`renderSurface`] / `SurfacePreview`. */
export interface SurfaceState {
	surfaceId: string;
	/** Components indexed by id (the renderer accepts an array or an id-keyed map). */
	components: Record<string, JsonObject>;
	dataModel: Record<string, unknown>;
}

/** Reserved object keys are never surface ids, component ids or data keys from untrusted envelope JSON. */
function safeKey(key: string): boolean {
	return key !== '__proto__' && key !== 'constructor' && key !== 'prototype';
}

function ownValue<T>(map: Record<string, T>, key: string): T | undefined {
	return Object.prototype.hasOwnProperty.call(map, key) ? map[key] : undefined;
}

function mergeSafe(target: Record<string, unknown>, source: JsonObject): void {
	for (const [key, value] of Object.entries(source)) {
		if (safeKey(key)) target[key] = value;
	}
}

/** The surface id an A2UI envelope list names (for a stable frame id when a frame carries none). */
export function surfaceIdFromEnvelopes(envelopes: unknown[]): string {
	for (const entry of envelopes) {
		if (!isObject(entry)) continue;
		for (const key of ['createSurface', 'updateComponents', 'updateDataModel', 'deleteSurface']) {
			const payload = entry[key];
			if (isObject(payload) && typeof payload.surfaceId === 'string' && payload.surfaceId) {
				return payload.surfaceId;
			}
		}
	}
	return '';
}

/**
 * Apply one frame's A2UI 1.0 envelope list to a surface map, mirroring the public widget's `applyEnvelopes`: a
 * repeated `createSurface` replaces the surface, `updateComponents` merges by id, `updateDataModel` accepts both
 * `{path, value}` and `{data}`/`{value}`, and `deleteSurface` removes it. Returns true when any surface changed.
 */
export function applySurfaceEnvelopes(surfaces: Record<string, SurfaceState>, envelopes: unknown[]): boolean {
	if (!Array.isArray(envelopes)) return false;
	let changed = false;
	for (const entry of envelopes) {
		if (!isObject(entry)) continue;
		if (isObject(entry.createSurface)) {
			const created = entry.createSurface;
			const sid = typeof created.surfaceId === 'string' ? created.surfaceId : '';
			if (!sid || !safeKey(sid)) continue;
			const idx = indexComponents(created.components);
			const data = created.dataModel != null ? created.dataModel : created.data;
			let model: Record<string, unknown> = {};
			if (isObject(data)) {
				try {
					model = JSON.parse(JSON.stringify(data)) as Record<string, unknown>;
				} catch {
					model = { ...data };
				}
			}
			surfaces[sid] = { surfaceId: sid, components: idx.components, dataModel: model };
			changed = true;
		} else if (isObject(entry.updateComponents)) {
			const upd = entry.updateComponents;
			const sid = typeof upd.surfaceId === 'string' ? upd.surfaceId : '';
			const target = ownValue(surfaces, sid);
			if (!target) continue;
			const next = indexComponents(upd.components);
			for (const [cid, component] of Object.entries(next.components)) {
				if (safeKey(cid)) target.components[cid] = component;
			}
			changed = true;
		} else if (isObject(entry.updateDataModel)) {
			const dm = entry.updateDataModel;
			const sid = typeof dm.surfaceId === 'string' ? dm.surfaceId : '';
			const target = ownValue(surfaces, sid);
			if (!target) continue;
			if (typeof dm.path === 'string' && dm.path) {
				setPointer(target.dataModel, dm.path, dm.value);
			} else if (isObject(dm.data)) {
				mergeSafe(target.dataModel, dm.data);
			} else if (isObject(dm.value)) {
				mergeSafe(target.dataModel, dm.value);
			}
			changed = true;
		} else if (isObject(entry.deleteSurface)) {
			const del = entry.deleteSurface;
			const sid = typeof del.surfaceId === 'string' ? del.surfaceId : '';
			if (sid && ownValue(surfaces, sid)) {
				delete surfaces[sid];
				changed = true;
			}
		}
	}
	return changed;
}

function el(doc: Document, tag: string, cls?: string): HTMLElement {
	const node = doc.createElement(tag);
	if (cls) node.className = cls;
	return node;
}

/** Render one surface from a template's components array (or id-keyed map) into `container` (cleared first). */
export function renderSurface(
	doc: Document,
	container: HTMLElement,
	surfaceId: string,
	rawComponents: unknown,
	dataModel: Record<string, unknown>,
	opts: RenderOpts = {},
): HTMLElement {
	while (container.firstChild) container.removeChild(container.firstChild);
	const indexed = indexComponents(rawComponents);
	const model: JsonObject = isObject(dataModel) ? dataModel : {};
	if (!indexed.root) return container;
	const wrapper = el(doc, 'div', 'a2ui-surface');
	wrapper.setAttribute('data-surface-id', surfaceId);
	const seen = new Set<string>();
	const tabsState: Record<string, number> = {};

	const renderComponent = (rawId: unknown, depth: number): HTMLElement | null => {
		if (typeof rawId !== 'string' || !rawId || !safeKey(rawId)) return null;
		if (seen.has(rawId) || depth > 24) return null;
		const component = ownValue(indexed.components, rawId);
		if (!component) return null;
		seen.add(rawId);
		try {
			return build(component, rawId, depth);
		} finally {
			seen.delete(rawId);
		}
	};

	const childNode = (component: JsonObject, depth: number): HTMLElement | null => {
		return typeof component.child === 'string' ? renderComponent(component.child, depth + 1) : null;
	};

	const appendChildren = (parent: HTMLElement, component: JsonObject, depth: number): void => {
		for (const child of childrenOf(component)) {
			const node = renderComponent(child, depth + 1);
			if (node) parent.appendChild(node);
		}
	};

	const build = (c: JsonObject, id: string, depth: number): HTMLElement | null => {
		const kind = c.component;
		if (kind === 'Card') {
			const node = el(doc, 'div', 'a2ui-card');
			const body = childNode(c, depth);
			if (body) node.appendChild(body);
			return node;
		}
		if (kind === 'Column' || kind === 'List') {
			const horizontal = kind === 'List' && c.direction === 'horizontal';
			const node = el(doc, 'div', horizontal ? 'a2ui-row' : 'a2ui-col');
			if (typeof c.justify === 'string') node.setAttribute('data-justify', c.justify);
			if (typeof c.align === 'string') node.setAttribute('data-align', c.align);
			if (kind === 'List') node.setAttribute('data-list', '');
			appendChildren(node, c, depth);
			return node;
		}
		if (kind === 'Row') {
			const node = el(doc, 'div', 'a2ui-row');
			if (typeof c.justify === 'string') node.setAttribute('data-justify', c.justify);
			if (typeof c.align === 'string') node.setAttribute('data-align', c.align);
			appendChildren(node, c, depth);
			return node;
		}
		if (kind === 'Text') {
			const node = el(doc, 'div', 'a2ui-text' + (c.variant === 'caption' ? ' a2ui-caption' : ''));
			node.textContent = textOf(c.text, model);
			return node;
		}
		if (kind === 'Button') {
			const variant =
				c.variant === 'primary' ? ' a2ui-primary' : c.variant === 'borderless' ? ' a2ui-borderless' : '';
			const node = el(doc, 'button', `a2ui-btn${variant}`);
			node.setAttribute('type', 'button');
			const label = childNode(c, depth);
			if (label) node.appendChild(label);
			const event = isObject(c.action) && isObject(c.action.event) ? c.action.event : null;
			if (event && typeof event.name === 'string' && event.name) {
				const actionName = event.name;
				node.addEventListener('click', () => {
					const context: Record<string, unknown> = {};
					if (isObject(event.context)) {
						for (const [key, value] of Object.entries(event.context)) {
							context[key] = resolveValue(value, model);
						}
					}
					opts.onAction?.({
						surfaceId,
						name: actionName,
						sourceComponentId: id,
						context,
						userMessage: event.userMessage !== undefined ? textOf(event.userMessage, model) : '',
					});
				});
			} else {
				(node as HTMLButtonElement).disabled = true;
			}
			return node;
		}
		if (kind === 'Image') {
			const url = safeUrl(textOf(c.url, model));
			if (!url) return null;
			const node = el(doc, 'img', 'a2ui-img');
			node.setAttribute('src', url);
			node.setAttribute('alt', textOf(c.description, model));
			node.setAttribute('loading', 'lazy');
			node.setAttribute('referrerpolicy', 'no-referrer');
			if (typeof c.fit === 'string') node.setAttribute('data-fit', c.fit);
			if (typeof c.variant === 'string') node.setAttribute('data-variant', c.variant);
			return node;
		}
		if (kind === 'Icon') {
			const node = el(doc, 'span', 'a2ui-icon');
			node.setAttribute('aria-hidden', 'true');
			node.textContent = typeof c.name === 'string' ? c.name : '';
			return node;
		}
		if (kind === 'Divider') {
			const node = el(doc, 'div', `a2ui-divider${c.axis === 'vertical' ? ' a2ui-divider-v' : ''}`);
			node.setAttribute('role', 'separator');
			return node;
		}
		if (kind === 'TextField') {
			const node = el(doc, 'label', 'a2ui-field');
			const label = el(doc, 'span', 'a2ui-label');
			label.textContent = textOf(c.label, model);
			node.appendChild(label);
			const input =
				c.variant === 'longText' ? el(doc, 'textarea', 'a2ui-input') : el(doc, 'input', 'a2ui-input');
			if (c.variant !== 'longText') {
				const type = c.variant === 'number' ? 'number' : c.variant === 'obscured' ? 'password' : 'text';
				input.setAttribute('type', type);
			}
			const value = textOf(c.value, model);
			(input as HTMLInputElement | HTMLTextAreaElement).value = value;
			const placeholder = c.placeholder == null ? '' : textOf(c.placeholder, model);
			input.setAttribute('placeholder', placeholder);
			if (isObject(c.value) && typeof c.value['@path'] === 'string') {
				const path = c.value['@path'];
				input.addEventListener('input', () => {
					setPointer(model, path, (input as HTMLInputElement | HTMLTextAreaElement).value);
					opts.onDataChange?.(surfaceId);
				});
			}
			node.appendChild(input);
			return node;
		}
		if (kind === 'CheckBox') {
			const node = el(doc, 'label', 'a2ui-check');
			const checkbox = el(doc, 'input') as HTMLInputElement;
			checkbox.setAttribute('type', 'checkbox');
			checkbox.checked = resolveValue(c.value, model) === true;
			if (isObject(c.value) && typeof c.value['@path'] === 'string') {
				const path = c.value['@path'];
				checkbox.addEventListener('change', () => {
					setPointer(model, path, checkbox.checked);
					opts.onDataChange?.(surfaceId);
				});
			}
			node.appendChild(checkbox);
			const text = el(doc, 'span');
			text.textContent = textOf(c.label, model);
			node.appendChild(text);
			return node;
		}
		if (kind === 'ChoicePicker') {
			const node = el(doc, 'div', 'a2ui-choice');
			const label = el(doc, 'div', 'a2ui-label');
			label.textContent = textOf(c.label, model);
			node.appendChild(label);
			const multiple = c.variant === 'multipleSelection';
			const options = Array.isArray(c.options) ? c.options : [];
			const current = resolveValue(c.value, model);
			for (const option of options) {
				const row = el(doc, 'label', 'a2ui-check');
				const input = el(doc, 'input') as HTMLInputElement;
				input.setAttribute('type', multiple ? 'checkbox' : 'radio');
				input.setAttribute('name', `a2ui-${surfaceId}-${id}`);
				const value = isObject(option) && typeof option.value === 'string' ? option.value : '';
				input.value = value;
				input.checked = multiple ? Array.isArray(current) && current.includes(value) : current === value;
				if (isObject(c.value) && typeof c.value['@path'] === 'string') {
					const path = c.value['@path'];
					input.addEventListener('change', () => {
						if (multiple) {
							const resolved = resolveValue(c.value, model);
							const array: string[] = Array.isArray(resolved)
								? resolved.filter((v): v is string => typeof v === 'string')
								: [];
							const at = array.indexOf(input.value);
							if (input.checked && at < 0) array.push(input.value);
							if (!input.checked && at >= 0) array.splice(at, 1);
							setPointer(model, path, array);
						} else {
							setPointer(model, path, input.value);
						}
						opts.onDataChange?.(surfaceId);
					});
				}
				row.appendChild(input);
				const text = el(doc, 'span');
				text.textContent = isObject(option) ? textOf(option.label, model) : String(option ?? '');
				row.appendChild(text);
				node.appendChild(row);
			}
			return node;
		}
		if (kind === 'Slider') {
			const node = el(doc, 'label', 'a2ui-field');
			const label = el(doc, 'span', 'a2ui-label');
			label.textContent = textOf(c.label, model);
			node.appendChild(label);
			const slider = el(doc, 'input', 'a2ui-slider') as HTMLInputElement;
			slider.setAttribute('type', 'range');
			const min = typeof c.min === 'number' ? c.min : 0;
			const max = typeof c.max === 'number' ? c.max : 100;
			slider.setAttribute('min', String(min));
			slider.setAttribute('max', String(max));
			if (typeof c.steps === 'number' && c.steps > 0) {
				slider.setAttribute('step', String((max - min) / c.steps));
			}
			const current = resolveValue(c.value, model);
			slider.value = typeof current === 'number' ? String(current) : '0';
			if (isObject(c.value) && typeof c.value['@path'] === 'string') {
				const path = c.value['@path'];
				slider.addEventListener('input', () => {
					setPointer(model, path, Number(slider.value));
					opts.onDataChange?.(surfaceId);
				});
			}
			node.appendChild(slider);
			return node;
		}
		if (kind === 'Tabs') {
			const node = el(doc, 'div', 'a2ui-tabs');
			const tabs = Array.isArray(c.tabs) ? c.tabs.filter(isObject) : [];
			if (!tabs.length) return node;
			if (typeof tabsState[id] !== 'number') tabsState[id] = 0;
			const bar = el(doc, 'div', 'a2ui-tabbar');
			const body = el(doc, 'div', 'a2ui-tabbody');
			const buttons: HTMLButtonElement[] = [];
			const paint = () => {
				while (body.firstChild) body.removeChild(body.firstChild);
				const activeIndex = tabsState[id] ?? 0;
				for (let i = 0; i < buttons.length; i++) {
					buttons[i]!.setAttribute('aria-selected', i === activeIndex ? 'true' : 'false');
				}
				const active = tabs[activeIndex] ?? tabs[0];
				if (!active) return;
				const content = typeof active.child === 'string' ? renderComponent(active.child, depth + 1) : null;
				if (content) body.appendChild(content);
			};
			tabs.forEach((tab, index) => {
				const button = el(doc, 'button', 'a2ui-tab') as HTMLButtonElement;
				button.setAttribute('type', 'button');
				button.textContent = textOf(tab.title, model);
				button.addEventListener('click', () => {
					tabsState[id] = index;
					paint();
				});
				buttons.push(button);
				bar.appendChild(button);
			});
			node.appendChild(bar);
			node.appendChild(body);
			paint();
			return node;
		}
		if (kind === 'Modal') {
			const node = el(doc, 'div', 'a2ui-card a2ui-modal');
			if (typeof c.trigger === 'string') {
				const trigger = renderComponent(c.trigger, depth + 1);
				if (trigger) node.appendChild(trigger);
			}
			if (typeof c.content === 'string') {
				const content = renderComponent(c.content, depth + 1);
				if (content) node.appendChild(content);
			}
			return node;
		}
		if (typeof c.child === 'string') return childNode(c, depth);
		const kids = childrenOf(c);
		if (kids.length) {
			const node = el(doc, 'div', 'a2ui-col');
			appendChildren(node, c, depth);
			return node;
		}
		return null;
	};

	const node = renderComponent(indexed.root, 0);
	if (node) {
		wrapper.appendChild(node);
		container.appendChild(wrapper);
	}
	return container;
}

/** Sample data helper re-exported for preview callers that hold slots rather than a built template. */
export type { SurfaceSlot };
export { pointer };

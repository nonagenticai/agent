// J14 template-upgrade preview: turn the read-only `previewConflicts` answer into the compact lines the adopt
// section shows and a one-line headline. Pure; the page owns the request and clears it when the adopt selection
// changes. Nothing here is stored until the cut.
import type { ConflictPreview, ProjectedConflict } from '$lib/api/types/release';
import { OBJECT_LABEL } from './conflicts';
import { KIND_TITLE, MINE_LABEL, causeText } from './conflicts-J16';

/** One projected conflict, ready to render: display labels and a readable cause. */
export interface PreviewLine {
	kind: string;
	object: string;
	key: string;
	detail: string;
	mine: string;
	cause: string | null;
}

export type PreviewState = 'empty' | 'conflicts' | 'blocked';

/** The compact list rows of a projected-conflict list (page: `previewLines(preview.conflicts)`). */
export function previewLines(list: ProjectedConflict[]): PreviewLine[] {
	return list.map((c) => ({
		kind: KIND_TITLE[c.kind] ?? c.kind,
		object: OBJECT_LABEL[c.object] ?? c.object,
		key: c.key,
		detail: c.detail,
		mine: MINE_LABEL[c.tenant_row] ?? c.tenant_row,
		cause: causeText({ cause: c.cause }),
	}));
}

/** What the preview is: nothing, conflicts/warnings to read, or a compile refusal (`blocks`). */
export function previewState(p: ConflictPreview): PreviewState {
	if (p.blocks.length) return 'blocked';
	return p.conflicts.length + p.warnings.length ? 'conflicts' : 'empty';
}

/** The one-line verdict of a preview (empty preview = "No conflicts with this selection"). */
export function previewHeadline(p: ConflictPreview): string {
	if (p.blocks.length) {
		const n = p.blocks.length;
		return `This selection does not compile: ${n} problem${n === 1 ? '' : 's'} must be fixed before cutting.`;
	}
	const total = p.conflicts.length + p.warnings.length;
	if (!total) return 'No conflicts with this selection';
	const parts = [`${p.conflicts.length} conflict${p.conflicts.length === 1 ? '' : 's'}`];
	if (p.warnings.length) parts.push(`${p.warnings.length} warning${p.warnings.length === 1 ? '' : 's'}`);
	return `This selection would raise ${parts.join(' and ')} with your refinements.`;
}

/** A stable key of the adopt selection, so a preview clears when the ticks change. */
export function adoptKey(layers: string[]): string {
	return [...new Set(layers)].sort().join('|');
}

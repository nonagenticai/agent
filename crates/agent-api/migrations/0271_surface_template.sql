-- 0271 — surface templates as a tenant design object (web presence): the per-job registry the `surface.show`
-- built-in renders from. Like a tenant rule definition (0229), a template is an overlay `extension` row, so
-- Draft-in-Test / Live-in-Production comes from the release snapshot it already covers ("every tenant row") and
-- the tenant isolation is the table's. The object list grows by name; drift-tolerant (DROP + ADD), forward-only.
--
-- Only the validated authoring API (`interaction::surface_template`) writes this object; the generic refinement
-- API still refuses it, exactly as it does `rule_slot`.

ALTER TABLE job_overlay_row
    DROP CONSTRAINT IF EXISTS job_overlay_row_object_check,
    ADD CONSTRAINT job_overlay_row_object_check CHECK (
        object IN ('activity', 'context_space', 'ontology_attribute', 'gate_option', 'knowledge_store',
                   'knowledge_pack', 'instruction', 'rule_slot', 'surface_template')
    );

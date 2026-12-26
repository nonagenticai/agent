-- 0307: add gate_judge to the tenant_service_endpoint service vocabulary (contract v1, issue #256).
--
-- Adds `gate_judge` as the 19th canonical BYO service (catalogue SHA
-- b7bdc1e1bde6560bd6f28b5ff46d263dcc851b6b1e4628f265f471e25313c059): the dedicated R1 reply-gate
-- judge for platform F3/F5/F7. The 0306 table CHECK listed the previous 18 keys; replace only that
-- constraint. Replace-only: the table, columns, RLS policies and grants are unchanged.

ALTER TABLE tenant_service_endpoint
    DROP CONSTRAINT IF EXISTS tenant_service_endpoint_service_check,
    ADD CONSTRAINT tenant_service_endpoint_service_check
        CHECK (service IN (
            'llm_small', 'llm_medium', 'llm_large', 'decision_model', 'embedding', 'reranker',
            'vlm', 'ocr', 'asr', 'tts', 'image_gen', 'video_gen', 'unlimited_svg', 'jeveration',
            'docling', 'media_discovery', 'strata_rag', 'strata_ingest', 'gate_judge'));

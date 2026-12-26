-- 0307: add gate_judge to the tenant_service_endpoint service vocabulary (contract v1, issue #256).
--
-- Adds `gate_judge` as the 19th canonical BYO service (catalogue SHA
-- ec6699b7f134a52332d69ad1f856756b784da0302c0b93652c61a1e1ee1373db): the dedicated R1 reply-gate
-- judge for platform F3/F5/F7. The 0306 table CHECK listed the previous 18 keys; replace only that
-- constraint. Replace-only: the table, columns, RLS policies and grants are unchanged.

ALTER TABLE tenant_service_endpoint
    DROP CONSTRAINT IF EXISTS tenant_service_endpoint_service_check,
    ADD CONSTRAINT tenant_service_endpoint_service_check
        CHECK (service IN (
            'llm_small', 'llm_medium', 'llm_large', 'decision_model', 'embedding', 'reranker',
            'vlm', 'ocr', 'asr', 'tts', 'image_gen', 'video_gen', 'unlimited_svg', 'jeveration',
            'docling', 'media_discovery', 'strata_rag', 'strata_ingest', 'gate_judge'));

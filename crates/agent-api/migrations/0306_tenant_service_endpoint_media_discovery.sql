-- 0306: add media_discovery to the tenant_service_endpoint service vocabulary (contract v2, #261).
--
-- Contract v2 adds `media_discovery` as an 18th canonical BYO service (catalogue SHA
-- 2693128a…). The 0300 table CHECK listed the original 17 keys; replace only that constraint.
-- Replace-only: the table, columns, RLS policies and grants are unchanged.

ALTER TABLE tenant_service_endpoint
    DROP CONSTRAINT IF EXISTS tenant_service_endpoint_service_check,
    ADD CONSTRAINT tenant_service_endpoint_service_check
        CHECK (service IN (
            'llm_small', 'llm_medium', 'llm_large', 'decision_model', 'embedding', 'reranker',
            'vlm', 'ocr', 'asr', 'tts', 'image_gen', 'video_gen', 'unlimited_svg', 'jeveration',
            'docling', 'media_discovery', 'strata_rag', 'strata_ingest'));

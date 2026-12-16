-- 0283 — web chat session attribution (forward-only, drift-tolerant): where the visitor landed and the
-- campaign parameters of that landing URL, so the conversation export to Conveyor CRM carries the
-- acquisition source. Values are validated and normalised in agent-api (same-origin landing URL, http(s)
-- referrer, UTM values only); the columns are nullable and bounded so an old writer keeps working.
ALTER TABLE web_chat_session
    ADD COLUMN IF NOT EXISTS landing_url   text,
    ADD COLUMN IF NOT EXISTS referrer_url  text,
    ADD COLUMN IF NOT EXISTS utm_source    text,
    ADD COLUMN IF NOT EXISTS utm_medium    text,
    ADD COLUMN IF NOT EXISTS utm_campaign  text,
    ADD COLUMN IF NOT EXISTS utm_term      text,
    ADD COLUMN IF NOT EXISTS utm_content   text;

ALTER TABLE web_chat_session DROP CONSTRAINT IF EXISTS web_chat_session_landing_url_check;
ALTER TABLE web_chat_session ADD CONSTRAINT web_chat_session_landing_url_check
    CHECK (landing_url IS NULL OR (btrim(landing_url) <> '' AND char_length(landing_url) <= 1000));

ALTER TABLE web_chat_session DROP CONSTRAINT IF EXISTS web_chat_session_referrer_url_check;
ALTER TABLE web_chat_session ADD CONSTRAINT web_chat_session_referrer_url_check
    CHECK (referrer_url IS NULL OR (btrim(referrer_url) <> '' AND char_length(referrer_url) <= 1000));

ALTER TABLE web_chat_session DROP CONSTRAINT IF EXISTS web_chat_session_utm_check;
ALTER TABLE web_chat_session ADD CONSTRAINT web_chat_session_utm_check CHECK (
    (utm_source IS NULL   OR (btrim(utm_source) <> ''   AND char_length(utm_source) <= 200))
    AND (utm_medium IS NULL   OR (btrim(utm_medium) <> ''   AND char_length(utm_medium) <= 200))
    AND (utm_campaign IS NULL OR (btrim(utm_campaign) <> '' AND char_length(utm_campaign) <= 200))
    AND (utm_term IS NULL     OR (btrim(utm_term) <> ''     AND char_length(utm_term) <= 200))
    AND (utm_content IS NULL  OR (btrim(utm_content) <> ''  AND char_length(utm_content) <= 200)));

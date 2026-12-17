-- 0289 — web chat session locale (forward-only, drift-tolerant): the language the visitor asked to be answered in,
-- resolved by agent-api from the widget's requested locale, the browser's Accept-Language and the job's served
-- languages (`jobs.languages`). Nullable so an old writer keeps working and a legacy session falls back on its next
-- message. The value is a canonical primary language tag (two or three ASCII letters, lower-case).
ALTER TABLE web_chat_session ADD COLUMN IF NOT EXISTS locale text;

ALTER TABLE web_chat_session DROP CONSTRAINT IF EXISTS web_chat_session_locale_check;
ALTER TABLE web_chat_session ADD CONSTRAINT web_chat_session_locale_check
    CHECK (locale IS NULL OR (btrim(locale) <> '' AND char_length(locale) <= 16));

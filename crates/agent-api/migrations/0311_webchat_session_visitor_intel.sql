-- 0311 — visitor intel on a web chat session (forward-only, drift-tolerant): the client IP, the browser's
-- User-Agent and Cloudflare's CF-IPCountry, captured at session creation so a web-chat handover can render the
-- legacy chat-bridge / care-bus Telegram card (IP, geo, device). Nullable and bounded: an old writer keeps working.
ALTER TABLE web_chat_session
    ADD COLUMN IF NOT EXISTS client_ip  text,
    ADD COLUMN IF NOT EXISTS user_agent text,
    ADD COLUMN IF NOT EXISTS cf_country text;

ALTER TABLE web_chat_session DROP CONSTRAINT IF EXISTS web_chat_session_client_ip_check;
ALTER TABLE web_chat_session ADD CONSTRAINT web_chat_session_client_ip_check
    CHECK (client_ip IS NULL OR (btrim(client_ip) <> '' AND char_length(client_ip) <= 64));

ALTER TABLE web_chat_session DROP CONSTRAINT IF EXISTS web_chat_session_user_agent_check;
ALTER TABLE web_chat_session ADD CONSTRAINT web_chat_session_user_agent_check
    CHECK (user_agent IS NULL OR (btrim(user_agent) <> '' AND char_length(user_agent) <= 512));

ALTER TABLE web_chat_session DROP CONSTRAINT IF EXISTS web_chat_session_cf_country_check;
ALTER TABLE web_chat_session ADD CONSTRAINT web_chat_session_cf_country_check
    CHECK (cf_country IS NULL OR (btrim(cf_country) <> '' AND char_length(cf_country) <= 8));

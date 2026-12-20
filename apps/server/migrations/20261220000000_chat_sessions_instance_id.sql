-- Opaque per-row identity so chat deletion can target the exact session row it
-- released, even if a new chat later reuses the same client-supplied id.
ALTER TABLE chat_sessions ADD COLUMN session_instance_id TEXT;
UPDATE chat_sessions
   SET session_instance_id = md5(random()::text || clock_timestamp()::text)
 WHERE session_instance_id IS NULL;

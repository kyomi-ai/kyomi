-- Opaque per-row identity so chat deletion can target the exact session row it
-- released, even if a new chat later reuses the same client-supplied id.
ALTER TABLE chat_sessions ADD COLUMN session_instance_id TEXT;
UPDATE chat_sessions
   SET session_instance_id = lower(hex(randomblob(16)))
 WHERE session_instance_id IS NULL OR session_instance_id = '';
CREATE TRIGGER IF NOT EXISTS chat_sessions_instance_id_after_insert
AFTER INSERT ON chat_sessions
FOR EACH ROW
WHEN NEW.session_instance_id IS NULL OR NEW.session_instance_id = ''
BEGIN
    UPDATE chat_sessions
       SET session_instance_id = lower(hex(randomblob(16)))
     WHERE session_id = NEW.session_id;
END;

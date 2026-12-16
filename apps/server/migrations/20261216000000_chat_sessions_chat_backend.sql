-- KYO-1009: which backend answers a chat. NULL = Kyomi's own backend; otherwise the
-- id of the user's local agent (desktop app only, KYO-1005). Set when the chat is
-- created and never changed, so a chat keeps the backend it started with.
ALTER TABLE chat_sessions ADD COLUMN chat_backend TEXT;

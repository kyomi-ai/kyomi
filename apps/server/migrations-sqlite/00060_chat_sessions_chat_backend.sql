-- KYO-1009: see the PostgreSQL migration 20261216000000.
ALTER TABLE chat_sessions ADD COLUMN chat_backend TEXT;

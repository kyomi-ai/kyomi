-- KYO-1043: see the PostgreSQL migration 20261223000000.
ALTER TABLE chat_sessions ADD COLUMN agent_options TEXT;

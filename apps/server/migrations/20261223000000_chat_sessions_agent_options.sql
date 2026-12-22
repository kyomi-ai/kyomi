-- KYO-1043: the model and effort chosen for a chat answered by a local agent
-- (desktop app only), as JSON `{"model":{"value","name"},"effort":{"value","name"}}`
-- belonging to the chat's `chat_backend`. NULL = not known yet; `{}` = the agent
-- offers neither. Always NULL in server builds.
ALTER TABLE chat_sessions ADD COLUMN agent_options TEXT;
